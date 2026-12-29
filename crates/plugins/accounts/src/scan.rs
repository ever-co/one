//! The scan of an account (spec 081 plan §5.2, §5.3): what the `accounts` plugin installs into the
//! [`ever_one_account_api::AccountScans`] slot, so H59's `discovery` scans a connection as it
//! scans a server.
//!
//! A scan loads the connection (workspace-checked), opens its credential in memory, and lists
//! each readable kind page by page, **sequentially**, within: 5,000 objects in all (then
//! `truncated`), 90 seconds for the whole scan, 15 seconds per call, and half the provider's
//! hourly budget per connection (counted in `p_accounts.budgets`). A 429 with a short
//! `Retry-After` is waited out once per kind; a longer one ends the kind `timed_out` and keeps the
//! connection out of scans until then (`not_before`). A transient failure is retried twice (1 s,
//! then 4 s). A refused credential turns the connection `revoked` and refuses the scan. Before
//! each page of each kind, and once more before the inventory is handed to discovery, the
//! connection is read again: one disconnected, revoked or replaced since the scan began stops it
//! with no further call to the provider and no item kept.
//!
//! Each kind is one probe report (`ok`, `skipped`, `failed`, `timed_out`) and each of its items
//! names it as its probe, so a kind that did not list completely never makes its items `gone`
//! (H59 decision 17). Objects become items here ([`item_of`]): facts through the kind's
//! allow-list, tags whose key looks like a secret cut to their key, links to the other objects.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_account_api::{
    AccountError, AccountProvider, AccountScan, Credential, ListPage, ProviderObject,
};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_discovery_api::inventory::{
    Inventory, Item, MAX_ATTRS_BYTES, MAX_ITEMS, MAX_LINKS, MAX_NAME, ProbeReport, ProbeStatus,
    clean_text, key_of,
};
use ever_one_discovery_api::kinds::valid_kind;
use ever_one_discovery_api::{ScanRequest, SourceError, SourceRef};
use ever_one_plugin_api::ActionContext;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::store::{self, Connection, pg};
use crate::{Deps, connect};

/// The whole scan's time.
pub(crate) const SCAN_BUDGET: Duration = Duration::from_secs(90);
/// One call's time.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest `Retry-After` a scan waits out (once per kind).
pub(crate) const WAIT_AT_MOST: Duration = Duration::from_secs(10);
/// The longest wait a provider can impose on scans of a connection.
pub(crate) const NOT_BEFORE_AT_MOST: Duration = Duration::from_hours(1);
/// The back-off of the two retries of a transient failure.
const BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];
/// The most tags kept per item, and the longest tag.
const MAX_TAGS: usize = 50;
const MAX_TAG: usize = 200;

/// What the plugin installs into `AccountScans`.
pub(crate) struct Scanner(pub(crate) Deps);

#[async_trait]
impl AccountScan for Scanner {
    async fn places(
        &self,
        workspace: WorkspaceId,
        provider: &str,
    ) -> Result<Vec<SourceRef>, SourceError> {
        let connections = store::places(&self.0.pool, workspace, provider)
            .await
            .map_err(|e| SourceError::Internal(e.to_string()))?;
        let now = OffsetDateTime::now_utc();
        Ok(connections
            .into_iter()
            .map(|c| SourceRef {
                kind: ever_one_account_api::source_kind_of(provider),
                online: c.online(now),
                detail: c.external_name.clone(),
                id: c.id,
                name: c.name,
            })
            .collect())
    }

    async fn scan(
        &self,
        workspace: WorkspaceId,
        provider: &str,
        connection: &str,
        request: &ScanRequest,
    ) -> Result<Inventory, SourceError> {
        run(&self.0, workspace, provider, connection, request).await
    }
}

/// How one kind's listing ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KindEnd {
    status: ProbeStatus,
    note: Option<String>,
}

impl KindEnd {
    fn ok() -> Self {
        Self {
            status: ProbeStatus::Ok,
            note: None,
        }
    }

    fn with(status: ProbeStatus, note: &str) -> Self {
        Self {
            status,
            note: Some(note.to_owned()),
        }
    }
}

/// Why the scan stopped as a whole.
enum Stop {
    /// The provider refused the credential.
    Revoked,
    /// The connection is no longer the one the scan began with (disconnected, revoked or
    /// replaced meanwhile): no further call, and no item for it.
    Changed(SourceError),
}

/// Whether the connection is still the one `began` is: still there, `ok` or `degraded`, and with
/// the same credential (backend, fields, method) and account. Read again before each page of each
/// kind and before the inventory is handed over, so a disconnect, a revocation or a replacement
/// during a scan stops it without another call to the provider and without items.
async fn still_current(deps: &Deps, began: &Connection) -> Result<(), SourceError> {
    let workspace = began
        .workspace()
        .map_err(|e| SourceError::Internal(e.to_string()))?;
    let now = {
        let mut conn = deps
            .pool
            .acquire()
            .await
            .map_err(|e| SourceError::Internal(pg(e).to_string()))?;
        store::connection(&mut conn, workspace, &began.id)
            .await
            .map_err(|e| SourceError::Internal(e.to_string()))?
    };
    let Some(now) = now else {
        return Err(SourceError::NotFound);
    };
    if now.state == "disconnected" || now.disconnected_at.is_some() {
        return Err(SourceError::NotFound);
    }
    if !matches!(now.state.as_str(), "ok" | "degraded") {
        return Err(SourceError::Offline(format!(
            "the connection turned {} during the scan",
            now.state
        )));
    }
    if now.credential_backend != began.credential_backend
        || now.credential_fields != began.credential_fields
        || now.method != began.method
        || now.external_id != began.external_id
    {
        return Err(SourceError::Offline(
            "the connection's credential was replaced during the scan; scan again".into(),
        ));
    }
    Ok(())
}

/// Scans one connection (see the module).
///
/// # Errors
/// [`SourceError::NotFound`] (no such connection of the workspace and provider),
/// [`SourceError::Offline`] (not scannable now), [`SourceError::Refused`] (the credential was
/// refused), [`SourceError::Unsupported`] (the provider is not installed),
/// [`SourceError::Internal`] (storage or backend failures).
#[allow(
    clippy::too_many_lines,
    reason = "the steps of plan §5.2, read top to bottom"
)]
pub(crate) async fn run(
    deps: &Deps,
    workspace: WorkspaceId,
    provider_id: &str,
    id: &str,
    request: &ScanRequest,
) -> Result<Inventory, SourceError> {
    let internal = |e: OneError| SourceError::Internal(e.to_string());
    let started = Instant::now();
    let scanned_at_ms = u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)
        .unwrap_or_default();
    // 1. The connection, of this workspace and provider.
    let connection = {
        let mut conn = deps.pool.acquire().await.map_err(|e| internal(pg(e)))?;
        store::connection(&mut conn, workspace, id)
            .await
            .map_err(internal)?
            .filter(|c| c.provider == provider_id && c.state != "pending")
            .ok_or(SourceError::NotFound)?
    };
    if connection.state == "disconnected" {
        return Err(SourceError::NotFound);
    }
    if !matches!(connection.state.as_str(), "ok" | "degraded") {
        return Err(SourceError::Offline(format!(
            "the connection is {}",
            connection.state
        )));
    }
    if let Some(until) = connection.not_before
        && until > OffsetDateTime::now_utc()
    {
        return Err(SourceError::Offline(format!(
            "the provider asked to wait until {}",
            store::ts(Some(until)).unwrap_or_default()
        )));
    }
    let provider = deps.providers.get(provider_id).ok_or_else(|| {
        SourceError::Unsupported(format!("the `{provider_id}` provider is not installed"))
    })?;
    // 2. The credential, in memory for this scan only.
    let credential = connect::open(deps, &connection).await.map_err(|_| {
        SourceError::Internal("the connection's credential could not be read".into())
    })?;
    // 3–5. Each readable kind the request wants, in the provider's order.
    let limit = store::hourly_limit(provider.as_ref());
    let kinds: Vec<&'static str> = provider
        .capabilities()
        .into_iter()
        .filter(|k| connection.kinds_readable.iter().any(|r| r == k) && request.wants(k))
        .collect();
    let mut reports = Vec::new();
    let mut items = Vec::new();
    let mut truncated = false;
    let mut not_before: Option<Duration> = None;
    for kind in kinds {
        let kind_started = Instant::now();
        let mut found = 0_u32;
        let end = if truncated {
            KindEnd::with(ProbeStatus::Skipped, "the scan holds 5,000 items already")
        } else if started.elapsed() >= SCAN_BUDGET {
            KindEnd::with(ProbeStatus::TimedOut, "the scan's 90 seconds were spent")
        } else {
            match list_kind(
                deps,
                &provider,
                &connection,
                &credential,
                kind,
                started,
                limit,
                &mut items,
                &mut found,
                &mut truncated,
                &mut not_before,
            )
            .await
            {
                Ok(end) => end,
                Err(Stop::Revoked) => {
                    let _ = connect::revoke(deps, &Principal::System, &connection).await;
                    return Err(SourceError::Refused(
                        "the provider refused the credential; connect the account again".into(),
                    ));
                }
                Err(Stop::Changed(why)) => {
                    tracing::info!(connection = %connection.id, kind,
                        "accounts: a scan stopped: the connection changed while it ran");
                    return Err(why);
                }
            }
        };
        reports.push(ProbeReport {
            id: kind.to_owned(),
            version: 1,
            status: end.status,
            items: found,
            took_ms: u64::try_from(kind_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            note: end.note,
        });
    }
    // Last, before discovery keeps anything: a connection disconnected after the last call
    // leaves no items either.
    still_current(deps, &connection).await?;
    if let Some(wait) = not_before {
        let wait = wait.min(NOT_BEFORE_AT_MOST);
        let seconds = i64::try_from(wait.as_secs()).unwrap_or(3600);
        sqlx::query(
            "UPDATE p_accounts.connections
                SET not_before = now() + make_interval(secs => $2::double precision)
              WHERE id = $1",
        )
        .bind(&connection.id)
        .bind(seconds)
        .execute(&deps.pool)
        .await
        .map_err(|e| internal(pg(e)))?;
    }
    // `one_node` is the platform's word, never a provider's (spec 081): an adopted server's
    // item carries its server in One once its agent joined, and no other item has one. A server
    // removed since names nothing: its link is released.
    let joined = crate::adopt::joined(deps, &connection)
        .await
        .map_err(internal)?;
    for item in &mut items {
        item.attrs.remove("one_node");
        if let Some(server) = joined.get(&item.key) {
            item.attrs
                .insert("one_node".to_owned(), Value::String(server.clone()));
        }
    }
    let mut inventory = Inventory::assemble(
        scanned_at_ms,
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        reports,
        items,
    );
    inventory.truncated |= truncated;
    Ok(inventory)
}

// One guard per kind and scan. A repeated ID can hide a missing object even if the
// provider reports the expected page count and total. Keep opaque cursors out of notes.
#[derive(Default)]
struct ListingGuard {
    ids: BTreeSet<String>,
    cursors: BTreeSet<String>,
}

impl ListingGuard {
    fn accept(
        &mut self,
        kind: &str,
        listed: &ListPage,
        remaining: usize,
    ) -> Result<(), &'static str> {
        if let Some(next) = &listed.next
            && (next.is_empty() || !self.cursors.insert(next.clone()))
        {
            return Err("the provider returned an empty or repeated page token");
        }
        for object in listed
            .objects
            .iter()
            .filter(|o| o.kind == kind)
            .take(remaining)
        {
            if object.native_id.is_empty() || !self.ids.insert(key_of(kind, &object.native_id)) {
                return Err("the provider returned an empty or repeated object ID");
            }
        }
        Ok(())
    }
}

/// Lists one kind to its last page (or a limit), adding its items.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one kind's share of the scan's running state, each answer of the provider in turn"
)]
async fn list_kind(
    deps: &Deps,
    provider: &std::sync::Arc<dyn AccountProvider>,
    connection: &Connection,
    credential: &Credential,
    kind: &'static str,
    started: Instant,
    limit: i32,
    items: &mut Vec<Item>,
    found: &mut u32,
    truncated: &mut bool,
    not_before: &mut Option<Duration>,
) -> Result<KindEnd, Stop> {
    let Ok(workspace) = connection.workspace() else {
        return Ok(KindEnd::with(
            ProbeStatus::Failed,
            "the connection is malformed",
        ));
    };
    let mut page: Option<String> = None;
    let mut guard = ListingGuard::default();
    let kind_start = items.len();
    let mut waited = false;
    let mut retries = 0;
    loop {
        let left = SCAN_BUDGET.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(KindEnd::with(
                ProbeStatus::TimedOut,
                "the scan's 90 seconds were spent",
            ));
        }
        // Before each page (the first page is the kind's start): the connection as it is now.
        still_current(deps, connection)
            .await
            .map_err(Stop::Changed)?;
        let reserved = store::inventory_read_cost(provider.as_ref(), kind, page.as_deref());
        match store::spend(&deps.pool, &connection.id, reserved, limit).await {
            Ok(true) => {}
            Ok(false) => {
                return Ok(KindEnd::with(
                    ProbeStatus::Skipped,
                    "budget: half of the provider's hourly rate is spent",
                ));
            }
            Err(_) => {
                return Ok(KindEnd::with(
                    ProbeStatus::Failed,
                    "the budget could not be read",
                ));
            }
        }
        let within = left.min(CALL_TIMEOUT);
        let answer = tokio::time::timeout(
            within,
            provider.list(
                &connect::cx(workspace, &connection.id, credential, within),
                kind,
                page.as_deref(),
            ),
        )
        .await
        .unwrap_or_else(|_| Err(AccountError::Transient("the call took too long".into())));
        match answer {
            Ok(listed) => {
                retries = 0;
                let used = i32::try_from(listed.calls).unwrap_or(i32::MAX);
                if used > reserved
                    && store::count(&deps.pool, &connection.id, used - reserved)
                        .await
                        .is_err()
                {
                    items.truncate(kind_start);
                    *found = 0;
                    return Ok(KindEnd::with(
                        ProbeStatus::Failed,
                        "the budget could not be updated",
                    ));
                }
                if let Err(note) =
                    guard.accept(kind, &listed, MAX_ITEMS.saturating_sub(items.len()))
                {
                    items.truncate(kind_start);
                    *found = 0;
                    return Ok(KindEnd::with(ProbeStatus::Failed, note));
                }
                for object in listed.objects {
                    if object.kind != kind {
                        continue;
                    }
                    if items.len() >= MAX_ITEMS {
                        *truncated = true;
                        return Ok(KindEnd::with(ProbeStatus::Ok, "truncated at 5,000 items"));
                    }
                    items.push(item_of(&object));
                    *found += 1;
                }
                match listed.next {
                    Some(next) => page = Some(next),
                    None => return Ok(KindEnd::ok()),
                }
            }
            Err(AccountError::Unauthorized(_)) => return Err(Stop::Revoked),
            Err(AccountError::RateLimited { retry_after }) => {
                let wait = retry_after.unwrap_or(Duration::from_mins(1));
                let left = SCAN_BUDGET.saturating_sub(started.elapsed());
                if !waited && wait <= WAIT_AT_MOST && wait < left {
                    waited = true;
                    tokio::time::sleep(wait).await;
                    continue;
                }
                *not_before = Some(not_before.map_or(wait, |w| w.max(wait)));
                return Ok(KindEnd::with(
                    ProbeStatus::TimedOut,
                    "rate limited by the provider",
                ));
            }
            Err(AccountError::Transient(why)) => {
                if let Some(pause) = BACKOFF.get(retries) {
                    retries += 1;
                    if *pause < SCAN_BUDGET.saturating_sub(started.elapsed()) {
                        tokio::time::sleep(*pause).await;
                        continue;
                    }
                }
                return Ok(KindEnd::with(
                    ProbeStatus::Failed,
                    &credential
                        .redact(&why)
                        .chars()
                        .take(300)
                        .collect::<String>(),
                ));
            }
            Err(AccountError::Forbidden { .. }) => {
                return Ok(KindEnd::with(
                    ProbeStatus::Skipped,
                    "the credential may not read this kind",
                ));
            }
            Err(AccountError::Unsupported(_)) => {
                return Ok(KindEnd::with(
                    ProbeStatus::Skipped,
                    "the provider does not list this kind",
                ));
            }
            Err(e @ (AccountError::NotFound | AccountError::Invalid(_))) => {
                // Discard partial results if a later page fails identity or shape checks.
                items.truncate(kind_start);
                *found = 0;
                return Ok(KindEnd::with(
                    ProbeStatus::Failed,
                    &credential
                        .redact(&e.to_string())
                        .chars()
                        .take(300)
                        .collect::<String>(),
                ));
            }
        }
    }
}

/// A tag as it may be stored: one whose key looks like a secret's name, or whose value looks like
/// a secret, is cut to its key.
fn tag_of(tag: &str) -> String {
    let tag = clean_text(tag);
    let split = tag.split_once('=').or_else(|| tag.split_once(':'));
    let cut = match split {
        Some((key, value)) => {
            if ever_one_secrets_api::looks::secret_name(key)
                || ever_one_secrets_api::looks::secret_value(value).is_some()
            {
                key.to_owned()
            } else {
                tag.clone()
            }
        }
        None if ever_one_secrets_api::looks::secret_value(&tag).is_some() => String::new(),
        None => tag.clone(),
    };
    cut.chars().take(MAX_TAG).collect()
}

/// One provider object as an item (plan §5.3).
pub(crate) fn item_of(object: &ProviderObject) -> Item {
    let kind = object.kind.as_str();
    let snapshot = kind == ever_one_account_api::kinds::SNAPSHOT;
    let name = if snapshot {
        format!("Snapshot {}", clean_text(&object.native_id))
            .chars()
            .take(MAX_NAME)
            .collect()
    } else {
        let clean: String = clean_text(&object.name)
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NAME)
            .collect();
        if clean.trim().is_empty() {
            clean_text(&object.native_id)
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_NAME)
                .collect::<String>()
        } else {
            clean
        }
    };
    let name = if name.trim().is_empty() {
        "unnamed".to_owned()
    } else {
        name
    };
    let mut item = Item::new(kind, &object.native_id, name).in_state(object.state);
    kind.clone_into(&mut item.probe);
    let mut attrs = ever_one_account_api::kinds::keep_facts(kind, object.facts.clone());
    let tags: Vec<Value> = object
        .tags
        .iter()
        .take(if snapshot { 0 } else { MAX_TAGS })
        .map(|t| tag_of(t))
        .filter(|t| !t.is_empty())
        .map(Value::String)
        .collect();
    if !tags.is_empty() {
        attrs.insert("tags".to_owned(), Value::Array(tags));
    }
    // An item whose facts are too large keeps the kind's summary facts only.
    let size = serde_json::to_vec(&attrs).map_or(usize::MAX, |b| b.len());
    if size > MAX_ATTRS_BYTES - 1024 {
        let summary = ever_one_account_api::kinds::spec(kind).map_or(&[][..], |s| s.summary);
        attrs.retain(|name, _| summary.contains(&name.as_str()));
        attrs.insert("facts_cut".to_owned(), Value::Bool(true));
    }
    item.attrs = attrs;
    for link in object
        .links
        .iter()
        .take(if snapshot { 0 } else { MAX_LINKS })
    {
        if valid_kind(&link.rel) && valid_kind(&link.kind) && !link.native_id.is_empty() {
            item.add_link(&link.rel, key_of(&link.kind, &link.native_id));
        }
    }
    item
}

/// Asks `discovery` for a scan of the connection, as the person (`discovery.scan` through the
/// action layer, so its permission and rate rules apply). The answer is the scan, or the reason
/// there is none; a connect or a scan request never fails because of it.
pub(crate) async fn ask_discovery(
    deps: &Deps,
    cx: &ActionContext,
    connection: &Connection,
) -> Value {
    let input = json!({
        "source_kind": ever_one_account_api::source_kind_of(&connection.provider),
        "source_id": connection.id,
    });
    match ever_one_plugin_api::actions::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "discovery.scan",
        input,
    )
    .await
    {
        Ok(scan) => scan,
        Err(e) => {
            let reason: String = e.to_string().chars().take(300).collect();
            json!({ "error": reason })
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_account_api::{ListPage, ObjectLink, ProviderObject, kinds};
    use ever_one_discovery_api::State;
    use serde_json::json;

    use super::{ListingGuard, item_of, tag_of};

    fn page(ids: &[&str], next: Option<&str>) -> ListPage {
        ListPage {
            objects: ids
                .iter()
                .map(|id| ProviderObject::new(kinds::SERVER, id, id))
                .collect(),
            next: next.map(str::to_owned),
            calls: 1,
        }
    }

    #[test]
    fn a_repeated_id_fails_only_the_current_listing_even_across_nonadjacent_pages() {
        let mut guard = ListingGuard::default();
        let first = page(&["1", "2"], Some("second"));
        let last = page(&["5", "1"], None);
        assert!(guard.accept(kinds::SERVER, &first, 6).is_ok());
        assert!(
            guard
                .accept(kinds::SERVER, &page(&["3", "4"], Some("last")), 4)
                .is_ok()
        );
        assert!(guard.accept(kinds::SERVER, &last, 2).is_err());
        assert!(
            ListingGuard::default()
                .accept(kinds::SERVER, &last, 2)
                .is_ok()
        );
        for ids in [&["1", "1"], &["1", ""], &["x y", "x_y"]] {
            assert!(
                ListingGuard::default()
                    .accept(kinds::SERVER, &page(ids, None), 2)
                    .is_err()
            );
        }
    }

    #[test]
    fn an_opaque_cursor_cycle_is_rejected_without_echoing_its_value() {
        let mut guard = ListingGuard::default();
        for cursor in ["sensitive-1", "sensitive-2"] {
            assert!(
                guard
                    .accept(kinds::SERVER, &page(&[], Some(cursor)), 20)
                    .is_ok()
            );
        }
        let note = guard
            .accept(kinds::SERVER, &page(&["1"], Some("sensitive-1")), 20)
            .unwrap_err();
        assert!(!note.contains("sensitive"));
    }

    #[test]
    fn snapshot_inventory_excludes_labels_links_and_access_fields() {
        let mut object = ProviderObject::new(kinds::SNAPSHOT, "1:snap-2", "PRIVATE")
            .fact("source_id", "1")
            .fact("url", "PRIVATE")
            .fact("regions", json!(["fra1"]));
        object.tags.push("PRIVATE".into());
        object.links.push(ObjectLink {
            rel: "related".into(),
            kind: kinds::SERVER.into(),
            native_id: "PRIVATE".into(),
        });
        let item = item_of(&object);
        assert_eq!(item.name, "Snapshot 1:snap-2");
        assert_eq!(item.attrs["source_id"], "1");
        assert_eq!(item.attrs["regions"], json!(["fra1"]));
        assert!(!json!(item).to_string().contains("PRIVATE"));
    }

    #[test]
    fn an_object_becomes_an_item_with_allowed_facts_cut_tags_and_links() {
        let mut object = ProviderObject::new(kinds::DATABASE, "db-1", "orders")
            .fact("engine", "pg")
            .fact("connection", "postgres://u:SENTINEL-H60-x@db/x");
        object.state = State::Running;
        object.tags = vec![
            "env=prod".into(),
            "api_token=SENTINEL-H60-tag".into(),
            "team:payments".into(),
        ];
        object.links = vec![ObjectLink {
            rel: "routes_to".into(),
            kind: kinds::SERVER.into(),
            native_id: "101".into(),
        }];
        let item = item_of(&object);
        assert_eq!(item.key, "cloud.database:db-1");
        assert_eq!(item.probe, kinds::DATABASE, "the kind is the item's probe");
        assert_eq!(item.state, State::Running);
        assert_eq!(item.attrs["engine"], json!("pg"));
        assert!(
            !item.attrs.contains_key("connection"),
            "outside the allow-list"
        );
        assert_eq!(
            item.attrs["tags"],
            json!(["env=prod", "api_token", "team:payments"])
        );
        assert!(!serde_json::to_string(&item).unwrap().contains("SENTINEL"));
        assert_eq!(item.links[0].to, "cloud.server:101");
        // A nameless object is named by its id.
        assert_eq!(
            item_of(&ProviderObject::new(kinds::BUCKET, "b-1", "")).name,
            "b-1"
        );
    }

    #[test]
    fn a_tag_with_a_secret_looking_key_or_value_keeps_its_key_only() {
        assert_eq!(tag_of("password=hunter2"), "password");
        assert_eq!(tag_of("owner=alice"), "owner=alice");
        assert_eq!(tag_of("web"), "web");
    }
}
