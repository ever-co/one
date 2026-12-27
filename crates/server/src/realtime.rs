//! `GET /rt/sse?topics=a,b,c` — the one real-time endpoint for every plugin.
//!
//! Every requested topic must match a plugin's declared [`TopicRule`], and the caller must pass
//! that rule's access check, before anything is attached. One refused topic refuses the request:
//! a page that silently receives half its streams is harder to debug than one that is told no.

use std::collections::HashMap;
use std::str::FromStr as _;
use std::sync::{LazyLock, Mutex, PoisonError};

use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use ever_one_core::{AccountId, Principal, WorkspaceId};
use ever_one_http_api::{ApiError, ClientIp, CurrentPrincipal, TopicAccess, TopicRule};
use serde::Deserialize;

use crate::app::AppState;

/// The most topics one connection may multiplex.
pub(crate) const MAX_TOPICS: usize = 32;

/// The most streams one browser session's account, or one address when signed out, may hold open on
/// this process (spec 007 S1). The page opens one per tab, so this is a lot of tabs.
pub(crate) const MAX_STREAMS: usize = 32;

/// The most streams one API key (a CLI, a CI job, an MCP client) may hold on this process.
pub(crate) const MAX_KEY_STREAMS: usize = 4;

/// The most streams all of one account's keys together may hold on this process. They never
/// count against the account's browser sessions, so a key cannot take the owner's tabs' streams.
pub(crate) const MAX_ACCOUNT_KEY_STREAMS: usize = 16;

/// The most streams everyone signed out may hold on this process together, whatever addresses they
/// name: the per-address cap is only as good as the address (spec 007 T7).
pub(crate) const MAX_ANONYMOUS_STREAMS: usize = 256;

static OPEN: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

/// One open stream, counted against each of its holders until it is dropped.
struct Slot(Vec<String>);

impl Slot {
    /// A slot under every `(holder, cap)`, or none if any holder is at its cap.
    fn take(holders: Vec<(String, usize)>) -> Option<Self> {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        if holders
            .iter()
            .any(|(holder, cap)| open.get(holder).copied().unwrap_or(0) >= *cap)
        {
            return None;
        }
        for (holder, _) in &holders {
            *open.entry(holder.clone()).or_default() += 1;
        }
        Some(Self(
            holders.into_iter().map(|(holder, _)| holder).collect(),
        ))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        for holder in &self.0 {
            if let Some(count) = open.get_mut(holder) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    open.remove(holder);
                }
            }
        }
    }
}

/// Whom a stream counts against, and how many each may hold: a key by itself and with the
/// account's other keys, a browser session (or the assistant) by its account, a signed-out
/// caller by its address and with everyone else signed out.
fn holders(principal: &Principal, ip: ClientIp) -> Vec<(String, usize)> {
    if let Principal::ApiKey { account, key, .. } = principal {
        return vec![
            (format!("key:{key}"), MAX_KEY_STREAMS),
            (format!("account-keys:{account}"), MAX_ACCOUNT_KEY_STREAMS),
        ];
    }
    principal.account().map_or_else(
        || {
            vec![
                (format!("ip:{}", ip.rate_key()), MAX_STREAMS),
                ("anonymous".to_owned(), MAX_ANONYMOUS_STREAMS),
            ]
        },
        |account| vec![(format!("account:{account}"), MAX_STREAMS)],
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct SseQuery {
    /// Comma-separated topic names (topics never contain commas).
    #[serde(default)]
    topics: String,
}

pub(crate) async fn sse(
    State(state): State<AppState>,
    CurrentPrincipal(principal): CurrentPrincipal,
    ip: ClientIp,
    headers: axum::http::HeaderMap,
    Query(query): Query<SseQuery>,
) -> Response {
    let topics: Vec<String> = query
        .topics
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    if topics.is_empty() || topics.len() > MAX_TOPICS {
        return ApiError::invalid(format!("ask for 1–{MAX_TOPICS} topics")).into_response();
    }
    for topic in &topics {
        if let Err(error) = authorize(&state, &principal, topic).await {
            return error.into_response();
        }
    }
    // Signed out, the holder is the address (the socket peer when no trusted proxy names one).
    let Some(slot) = Slot::take(holders(&principal, ip)) else {
        let why = if matches!(principal, Principal::ApiKey { .. }) {
            format!(
                "at most {MAX_KEY_STREAMS} live streams per key, and {MAX_ACCOUNT_KEY_STREAMS} for all of an account's keys"
            )
        } else {
            format!("at most {MAX_STREAMS} live streams at once; close a tab")
        };
        return ApiError::too_many(why).into_response();
    };
    let resumed = headers.contains_key("last-event-id");
    let watch = revoked(state.clone(), principal, topics.clone());
    // The slot lives as long as the stream: dropping the stream drops this future with it.
    let end = async move {
        let _slot = slot;
        watch.await;
    };
    ever_one_realtime::sse::stream(&state.hub, &topics, state.coalesce.clone(), resumed, end)
        .into_response()
}

/// Events after which an open stream checks its access again at once (spec 007 T4).
const REVOKING: &[&str] = &[
    "team.deleted",
    "member.removed",
    "member.role_changed",
    "role.changed",
    "role.deleted",
    "team.sso_changed",
    "team.second_factor_changed",
    "team.transferred",
    "session.revoked",
    // Spec 044 / H23 decision 12: a binding, group or support grant changed.
    "access.changed",
];

/// Resolves when the caller's access to one of `topics` is gone: once it watches, and after a
/// revoking event on their own topic or one of their teams', the session and every topic are checked
/// again (spec 007 T4).
/// Never resolves otherwise; the stream's age limit still applies.
async fn revoked(state: AppState, principal: Principal, topics: Vec<String>) {
    use ever_one_realtime::Delivery;

    let mut watched: Vec<String> = Vec::new();
    if let Some(account) = principal.account() {
        watched.push(format!("user:{account}"));
    }
    for topic in &topics {
        if let Some(workspace) = workspace_of(&state, topic) {
            let team = format!("team:{workspace}");
            if !watched.contains(&team) {
                watched.push(team);
            }
        }
    }
    let mut events = state.hub.subscribe_all(&watched);
    // A change between the request's check and this subscription was published to nobody here.
    if !still_allowed(&state, &principal, &topics).await {
        return;
    }
    while let Some(delivery) = events.recv().await {
        let revoking = match &delivery {
            Delivery::Event(e) => {
                REVOKING.contains(&e.event_type.as_str()) && concerns(e, &principal)
            }
            Delivery::Lagged { .. } => true,
        };
        if revoking && !still_allowed(&state, &principal, &topics).await {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// Whether a revoking event could concern this caller: a member event names its member, so
/// another member's removal or re-role does not re-check every stream in the team.
fn concerns(event: &ever_one_core::Event, principal: &Principal) -> bool {
    match (
        event.event_type.as_str(),
        event.data.get("account_id").and_then(|a| a.as_str()),
    ) {
        ("member.removed" | "member.role_changed" | "access.changed", Some(account)) => principal
            .account()
            .is_none_or(|me| me.to_string() == account),
        _ => true,
    }
}

/// The session is live and every topic still passes its rule. A database failure keeps the
/// stream (the next event, or its age limit, decides).
async fn still_allowed(state: &AppState, principal: &Principal, topics: &[String]) -> bool {
    if let Some(session) = principal.session() {
        let live = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM one_sessions
                             WHERE id = $1 AND revoked_at IS NULL AND expires_at > now())",
        )
        .bind(session.to_string())
        .fetch_one(&state.pool)
        .await;
        if matches!(live, Ok(false)) {
            return false;
        }
    }
    for topic in topics {
        if let Err(error) = authorize(state, principal, topic).await
            && error.status < 500
        {
            return false;
        }
    }
    true
}

/// The workspace a workspace-scoped topic names.
fn workspace_of(state: &AppState, topic: &str) -> Option<WorkspaceId> {
    let rule = state
        .topics
        .iter()
        .filter(|rule| topic.starts_with(rule.prefix))
        .max_by_key(|rule| rule.prefix.len())?;
    match rule.access {
        TopicAccess::Workspace { .. } => rule
            .subject(topic)
            .and_then(|s| WorkspaceId::from_str(s).ok()),
        _ => None,
    }
}

/// Checks one topic against the declared rules.
pub(crate) async fn authorize(
    state: &AppState,
    principal: &Principal,
    topic: &str,
) -> Result<(), ApiError> {
    let rule: &TopicRule = state
        .topics
        .iter()
        .filter(|rule| topic.starts_with(rule.prefix))
        .max_by_key(|rule| rule.prefix.len())
        .ok_or_else(|| ApiError::forbidden(format!("no plugin publishes `{topic}`")))?;
    match rule.access {
        TopicAccess::Public => Ok(()),
        TopicAccess::OwnAccount => {
            let account = principal.account().ok_or_else(ApiError::unauthenticated)?;
            let subject = rule.subject(topic).unwrap_or_default();
            if AccountId::from_str(subject).ok() == Some(account) {
                Ok(())
            } else {
                Err(ApiError::forbidden("that topic belongs to another account"))
            }
        }
        TopicAccess::Workspace { permission } => {
            if !principal.is_signed_in() {
                return Err(ApiError::unauthenticated());
            }
            let workspace = rule
                .subject(topic)
                .and_then(|s| WorkspaceId::from_str(s).ok())
                .ok_or_else(|| ApiError::invalid("the topic does not name a workspace"))?;
            state
                .authorizer
                .authorize(principal, workspace, permission)
                .await
                .map_err(ApiError::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::{AccountId, Principal, SessionId, WorkspaceId};
    use ever_one_http_api::ClientIp;

    use super::{
        MAX_ACCOUNT_KEY_STREAMS, MAX_ANONYMOUS_STREAMS, MAX_KEY_STREAMS, MAX_STREAMS, Slot, holders,
    };

    fn one(holder: &str, cap: usize) -> Vec<(String, usize)> {
        vec![(holder.to_owned(), cap)]
    }

    #[test]
    fn streams_are_capped_per_holder_and_released_on_drop() {
        let holder = format!("account:{}", ulid::Ulid::new());
        let held: Vec<Slot> = (0..MAX_STREAMS)
            .map(|_| Slot::take(one(&holder, MAX_STREAMS)).expect("under the cap"))
            .collect();
        assert!(
            Slot::take(one(&holder, MAX_STREAMS)).is_none(),
            "one too many"
        );
        assert!(
            Slot::take(one(&format!("account:{}", ulid::Ulid::new()), MAX_STREAMS)).is_some(),
            "someone else is not affected"
        );
        drop(held);
        assert!(
            Slot::take(one(&holder, MAX_STREAMS)).is_some(),
            "closing a stream frees its slot"
        );
    }

    /// A key the owner approved cannot take the owner's browser streams.
    #[test]
    fn keys_hold_their_own_streams_never_the_sessions() {
        let account = AccountId::new();
        let workspace = WorkspaceId::new();
        let key = |id: String| Principal::ApiKey {
            account,
            workspace,
            key: id,
            team_sso: false,
        };
        let ip = ClientIp(None);
        let mut held = Vec::new();
        for _ in 0..MAX_KEY_STREAMS {
            held.push(Slot::take(holders(&key("a".into()), ip)).expect("under the key's cap"));
        }
        assert!(
            Slot::take(holders(&key("a".into()), ip)).is_none(),
            "a key at its cap"
        );
        let mut n = 0;
        while held.len() < MAX_ACCOUNT_KEY_STREAMS {
            n += 1;
            held.push(
                Slot::take(holders(&key(format!("k{}", n / MAX_KEY_STREAMS)), ip))
                    .expect("under the account's keys' cap"),
            );
        }
        assert!(
            Slot::take(holders(&key("fresh".into()), ip)).is_none(),
            "the account's keys at theirs"
        );
        let session = Principal::Account {
            account,
            session: SessionId::new(),
        };
        let tabs: Vec<Slot> = (0..MAX_STREAMS)
            .map(|_| Slot::take(holders(&session, ip)).expect("the browser keeps every tab"))
            .collect();
        drop((held, tabs));
    }

    #[test]
    fn everyone_signed_out_shares_one_ceiling() {
        for address in ["10.9.0.1", "2001:db8::1"] {
            let held = holders(
                &Principal::Anonymous,
                ClientIp(Some(address.parse().unwrap())),
            );
            assert!(
                held.contains(&("anonymous".to_owned(), MAX_ANONYMOUS_STREAMS)),
                "{held:?}"
            );
        }
        // All or none: with the shared ceiling at its cap, a new address is refused and takes
        // nothing. (A ceiling of its own here, so other tests' streams are never refused.)
        let ceiling = format!("ceiling:{}", ulid::Ulid::new());
        let at = |n: &str| {
            vec![
                (format!("ip:{n}-{ceiling}"), MAX_STREAMS),
                (ceiling.clone(), 3),
            ]
        };
        let held: Vec<Slot> = ["a", "b", "c"]
            .into_iter()
            .map(|n| Slot::take(at(n)).expect("under the ceiling"))
            .collect();
        assert!(
            Slot::take(at("fresh")).is_none(),
            "a fresh address is still capped"
        );
        assert!(
            !super::OPEN
                .lock()
                .unwrap()
                .contains_key(&format!("ip:fresh-{ceiling}")),
            "a refused stream holds nothing"
        );
        drop(held);
    }

    /// Spec 044 / H23: `access.changed` re-checks streams; one that names an account re-checks that
    /// account's only, one that names none (a group's change) every stream.
    #[test]
    fn access_changes_concern_whom_they_name() {
        let me = AccountId::new();
        let principal = Principal::Account {
            account: me,
            session: SessionId::new(),
        };
        let event = |kind: &str, data: serde_json::Value| {
            ever_one_core::Event::new(
                ulid::Ulid::new(),
                1,
                "team:x",
                kind,
                time::OffsetDateTime::UNIX_EPOCH,
                data,
            )
        };
        assert!(super::REVOKING.contains(&"access.changed"));
        let mine = event(
            "access.changed",
            serde_json::json!({ "account_id": me.to_string() }),
        );
        let theirs = event(
            "access.changed",
            serde_json::json!({ "account_id": AccountId::new().to_string() }),
        );
        let group = event(
            "access.changed",
            serde_json::json!({ "group_id": "grp_1", "account_id": null }),
        );
        assert!(super::concerns(&mine, &principal));
        assert!(!super::concerns(&theirs, &principal));
        assert!(super::concerns(&group, &principal));
    }
}
