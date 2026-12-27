//! `discovery-node` — servers that run the node agent, as a discovery source (spec 080 / H59,
//! decision 14).
//!
//! Source kind `node`. A place is a node target of the workspace (`tgt_…`).
//!
//! - **Listing** ([`DiscoverySource::list`]): the workspace's own node targets, through the
//!   target directory ([`TargetDirectory::list`]), at most 500; a place is `online` when its
//!   agent is linked now, and its `detail` is its address or region when the target has one.
//! - **Scanning** a place:
//!   1. resolves the target through the target directory ([`TargetDirectory::resolve`]): it
//!      must be a `node` target **of the asking workspace**, else the place is not found (a
//!      platform target is not a workspace's place either);
//!   2. takes the link to its agent ([`TargetDirectory::link`]): none, or not connected, is
//!      `offline`;
//!   3. sends `inventory.scan` ([`SCAN_COMMAND`]) and follows the pages the agent answers with
//!      ([`ScanPage::next`], [`ScanRequest::page`]), at most [`MAX_PAGES`], and joins them. The
//!      platform validates the result, as every answer of a source.
//! - **Acting in place** on an adopted item (spec 080 decision 23): the same place check, then
//!   `adopted.aliases` ([`ALIASES_COMMAND`]) hands the agent the whole alias map with the plan
//!   ([`DiscoverySource::sync_aliases`]), and `adopted.<verb>` ([`Verb::command`]) carries one
//!   verb out on one adopted object, `{ "resource", "args" }`, with the principal and, for a verb
//!   that changes what runs, the plan ([`DiscoverySource::act`]). The agent acts only on objects
//!   of its alias map ([`NODE_VERBS`] and [`UNIT_VERBS`] are what it can do per kind).
//! - **What a server offers**: the verbs of a server are its agent's to say
//!   ([`DiscoverySource::verbs_from_place`]). Every scan carries what the agent carries out in
//!   place ([`InPlaceOffer`]: what its owner allows, of what it can do); a scan from an agent that
//!   says nothing offers nothing ([`NOT_SAID`]). The agent's answer to an alias map names each
//!   entry it dropped, with why, and what it offers ([`Synced`]); the rest of the map is in force.
//!   A verb not offered is said with [`DiscoverySource::not_offered`]: [`READ_OFF`],
//!   [`CONTROL_OFF`], or that the agent cannot do it there.
//! - **Coming online** ([`DiscoverySource::online_events`]): the `compute` plugin publishes
//!   [`LINKED_EVENT`] when a node's agent links; the platform scans a server the first time its
//!   agent links, once per agent process.
//! - **Changes** ([`changes`]): a server's agent that saw its container engine change says
//!   so on its link ([`ever_one_discovery_api::CHANGED_EVENT`]); the server's node target is
//!   said into the [`Changes`] slot, and the platform scans it again.
//!
//! The agent's refusals become the source's: not connected or no answer in time is `offline`
//! (asking again may work); a command the agent does not know is `unsupported` ("this server's
//! agent is too old to scan"; for `adopted.*`, what the host's owner sets to allow it,
//! [`READ_OFF`] or [`CONTROL_OFF`]: the agent's `ONE_AGENT_ADOPTED` is `off` by default and
//! `read` allows no change); anything the agent refused is `refused` (an alias map the node will
//! not take, with its reasons; an object that is gone: "scan again"); arguments it cannot read
//! are `invalid`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::{
    AgentCallError, AgentLink, CallContext, IdempotencyKey, TargetDirectory, TargetError,
    TargetKind, TargetRow,
};
use ever_one_discovery_api::adopt::{ALIASES_COMMAND, IN_PLACE};
use ever_one_discovery_api::page::{self, PageRef, ScanPage};
use ever_one_discovery_api::{
    ActRequest, Action, AliasMap, Changes, DiscoverySource, InPlaceOffer, Inventory, PlaceOnline,
    RefusedAlias, SCAN_COMMAND, ScanRequest, SourceError, SourceRef, Sources, Synced, Verb, kinds,
};
use ever_one_node_proto::NodeSinks;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("discovery-node"),
    name: "Servers as a discovery source",
    version: "0.1.0",
    description: "Scan servers that run the node agent: what runs there, read through the agent's link; operate adopted things there.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The source kind.
pub const KIND: &str = "node";

/// The most pages one scan may take (with half a mebibyte of items each, far more than the
/// largest inventory the platform accepts).
pub const MAX_PAGES: usize = 64;

/// What the agent can do in place to an adopted container or stack.
pub const NODE_VERBS: &[Verb] = &[
    Verb::Status,
    Verb::Logs,
    Verb::Start,
    Verb::Stop,
    Verb::Restart,
];

/// What the agent can do in place to an adopted service of the service manager.
pub const UNIT_VERBS: &[Verb] = &[
    Verb::Status,
    Verb::Logs,
    Verb::Start,
    Verb::Stop,
    Verb::Restart,
    Verb::Reload,
];

/// The event the `compute` plugin publishes when a node's agent links (`compute.node_linked`,
/// on `compute:<workspace>`): `{ "target", "server", "workspace", "boot" }`.
pub const LINKED_EVENT: &str = "compute.node_linked";

/// How long a verb may take on the node (a stack's restart stops and starts each container).
pub const ACT_TIMEOUT: Duration = Duration::from_secs(90);

/// How long handing the alias map over may take.
pub const ALIASES_TIMEOUT: Duration = Duration::from_secs(15);

/// The `node` source.
#[derive(Debug, Clone)]
pub struct NodeSource {
    directory: TargetDirectory,
}

impl NodeSource {
    /// A source that finds servers and their agents through `directory`.
    #[must_use]
    pub const fn new(directory: TargetDirectory) -> Self {
        Self { directory }
    }

    /// The live link to the agent of the place `id` of `workspace`: a node target of the
    /// workspace whose agent is connected now.
    async fn place(&self, workspace: WorkspaceId, id: &str) -> Result<AgentLink, SourceError> {
        let target = self
            .directory
            .resolve(id)
            .await
            .map_err(|e| directory_failed(&e))?
            .ok_or(SourceError::NotFound)?;
        if target.workspace != Some(workspace) || target.kind != TargetKind::Node {
            return Err(SourceError::NotFound);
        }
        let link = self
            .directory
            .link(id)
            .await
            .map_err(|e| directory_failed(&e))?
            .ok_or_else(|| SourceError::Offline("the server's agent is not connected".into()))?;
        if !link.connected() {
            return Err(SourceError::Offline(
                "the server's agent is not connected".into(),
            ));
        }
        Ok(link)
    }
}

/// The source's answer when the target directory could not be read: a fixed sentence (the
/// cause can quote storage, and a failed scan's error is shown to the workspace); the cause goes
/// to the log.
fn directory_failed(e: &ever_one_core::OneError) -> SourceError {
    tracing::warn!(error = %e, "discovery-node: the target directory could not be read");
    SourceError::Internal("the target directory could not be read".into())
}

/// The source's refusal for an agent's, during a scan.
fn refusal(e: TargetError) -> SourceError {
    match e {
        // Not connected; or no answer in time, or still running on the node: the same request
        // may pass later.
        TargetError::Unreachable(why)
        | TargetError::Transient(why)
        | TargetError::Capacity(why) => SourceError::Offline(why),
        TargetError::Unsupported(_) => {
            SourceError::Unsupported("this server's agent is too old to scan".into())
        }
        TargetError::Invalid(why) => SourceError::Refused(why),
    }
}

/// What a person reads when the server's agent does not have `adopted.aliases`, `adopted.status`
/// or `adopted.logs`: the host's owner left `ONE_AGENT_ADOPTED` off (the default), or the agent
/// is older than the setting.
pub const READ_OFF: &str = "Reading adopted things is off on this server. To allow it, set \
     ONE_AGENT_ADOPTED=read or control in the agent's environment and restart the agent.";

/// What a person reads when the server's agent does not have a verb that changes what runs
/// (`ONE_AGENT_ADOPTED` is `off` or `read`, or the agent is older than the setting).
pub const CONTROL_OFF: &str = "Control of adopted things is off on this server. To allow it, \
     set ONE_AGENT_ADOPTED=control in the agent's environment and restart the agent.";

/// What a person reads for a verb the server's agent does not say it carries out: it is older
/// than the agent that says so, or was built without the `adopted.*` commands.
pub const NOT_SAID: &str = "This server's agent does not say what it can do with adopted \
     things: it is older than this version of Ever One, or was built without them. Update the \
     agent, then scan the server again.";

/// What a person reads for a verb that changes what runs when the host's owner allows control
/// but the server's agent has no usable state directory to log each change in, so it makes none.
pub const NO_STATE_DIR: &str = "Control of adopted things is allowed on this server, but its \
     agent has no usable state directory to log each change in, so it makes none. To allow \
     changes, set ONE_AGENT_STATE to a directory owned by the agent's user and writable by nobody \
     else, and restart the agent.";

/// What a person reads for a verb the host's owner allows when the server's agent has not pinned
/// this platform's command key (it has no certificate from it yet), so it cannot tell that a
/// request comes from this platform: it takes no alias map and carries out nothing in place (spec
/// 025 decision 14).
pub const NO_CERTIFICATE: &str = "This server's agent has no certificate from this Ever One yet, \
     so it cannot tell that a request comes from it, and it acts on no adopted thing. It asks for \
     one each time it links to Ever One; its log says why it has none.";

/// What a person reads for a verb the server's agent cannot carry out on a thing of this kind
/// there, although its owner allows it (a service of the host, for an agent in a container).
fn cannot_here(kind: &str, verb: Verb) -> String {
    format!(
        "This server's agent cannot {} a {kind} there, so it is not offered.",
        verb.as_str()
    )
}

/// The agent's answer to `adopted.aliases` (`{ "aliases", "refused", "allows", "verbs",
/// "unlogged"?, "unsigned"? }`): the entries it dropped, and what it offers (with why control
/// offers less, or why nothing is offered, when it does). An agent older than the per-entry
/// answer says neither (it refuses a map it will not take whole); its `verbs` did not follow its
/// owner's setting, so they are not taken as an offer. Each dropped entry is read on its own: one that is not
/// `{ "resource", "why" }` is left out, and the others stand.
fn synced(answer: &Value) -> Synced {
    let refused = answer
        .get("refused")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value::<RefusedAlias>(entry.clone()).ok())
        .collect();
    let offer = answer
        .get("allows")
        .is_some()
        .then(|| serde_json::from_value::<InPlaceOffer>(answer.clone()).ok())
        .flatten();
    Synced { refused, offer }.bounded()
}

/// The source's refusal for the agent's answer to `command` (`adopted.aliases` or
/// `adopted.<verb>`).
///
/// - A command the agent does not advertise is `unsupported`, with what the host's owner can do
///   about it: [`READ_OFF`] for the map, `status` and `logs`, [`CONTROL_OFF`] for a verb that
///   changes what runs.
/// - The agent's codes (spec 025's `ErrorCode`, spec 080's `adopted.*` table): `forbidden` is
///   refused (not adopted here, an alias the node will not take, no confirmed plan, no state
///   directory for its log), `unsupported` is unsupported (it cannot do this to this object
///   here), `invalid` is invalid, `not_found` is refused with "scan again" (the object went or was
///   renamed since the last scan), `failed` is refused with the agent's sentence.
/// - A link that is down is offline. A command sent and not answered in time is offline for a
///   read and the map, and `unconfirmed` for a verb that changes what runs: it may have run, so
///   it is not offered as a retry (the same act key asks the agent's record instead).
#[must_use]
pub fn act_refusal(command: &str, e: AgentCallError) -> SourceError {
    match e {
        AgentCallError::Target(
            TargetError::Unreachable(why)
            | TargetError::Transient(why)
            | TargetError::Capacity(why),
        ) => SourceError::Offline(why),
        AgentCallError::Target(TargetError::Unsupported(_)) => {
            let reads = command == ALIASES_COMMAND
                || Verb::from_command(command).is_some_and(Verb::read_only);
            SourceError::Unsupported(if reads { READ_OFF } else { CONTROL_OFF }.to_owned())
        }
        AgentCallError::Target(TargetError::Invalid(why)) => SourceError::Refused(why),
        // Sent, and no answer in time: a verb that changes what runs may have run, so it is not
        // offered as a retry; a read (or a map, which replaces the whole) is.
        AgentCallError::Unconfirmed(why) => {
            if Verb::from_command(command).is_some_and(|verb| !verb.read_only()) {
                SourceError::Unconfirmed(why)
            } else {
                SourceError::Offline(why)
            }
        }
        AgentCallError::Refused { code, message } => match code.as_str() {
            "unsupported" => SourceError::Unsupported(message),
            "invalid" => SourceError::Invalid(message),
            "not_found" => SourceError::Refused("the object is gone: scan again".into()),
            // `forbidden`, `failed`, and a code of a newer agent.
            _ => SourceError::Refused(message),
        },
    }
}

/// A place's short line: its address when the target has one, else its region.
fn detail(row: &TargetRow) -> String {
    row.config
        .get("address")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
        .or_else(|| row.capabilities.regions.first().map(String::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// A fresh idempotency key: each send is its own command.
fn fresh_key(what: &str) -> IdempotencyKey {
    IdempotencyKey::derived(&format!("discovery-{what}:{}", ulid::Ulid::new()))
}

#[async_trait]
impl DiscoverySource for NodeSource {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn title(&self) -> &'static str {
        "Servers"
    }

    async fn list(&self, workspace: WorkspaceId) -> Result<Vec<SourceRef>, SourceError> {
        let listed = self
            .directory
            .list(workspace, Some(TargetKind::Node))
            .await
            .map_err(|e| directory_failed(&e))?;
        Ok(listed
            .into_iter()
            // The registry answers the workspace's own node targets; checked again here, as
            // every place of a source must be the asking workspace's.
            .filter(|t| t.row.kind == TargetKind::Node && t.row.workspace == Some(workspace))
            .map(|t| SourceRef {
                kind: KIND.into(),
                detail: detail(&t.row),
                id: t.row.id,
                name: t.row.name,
                online: t.linked,
            })
            .collect())
    }

    async fn scan(
        &self,
        workspace: WorkspaceId,
        id: &str,
        request: &ScanRequest,
    ) -> Result<Inventory, SourceError> {
        let link = self.place(workspace, id).await?;
        // One nonce per scan: each page is its own command with its own idempotency key.
        let nonce = ulid::Ulid::new().to_string();
        let mut pages: Vec<ScanPage> = Vec::new();
        let mut ask = ScanRequest {
            page: None,
            ..request.clone()
        };
        loop {
            if pages.len() >= MAX_PAGES {
                return Err(SourceError::Invalid(format!(
                    "the agent's answer has more than {MAX_PAGES} pages"
                )));
            }
            let offset = ask.page.as_ref().map_or(0, |p| p.offset);
            let key = IdempotencyKey::derived(&format!("discovery-scan:{nonce}:{offset}"));
            let payload =
                serde_json::to_value(&ask).map_err(|e| SourceError::Internal(e.to_string()))?;
            let answer = link
                .call(SCAN_COMMAND, payload, key)
                .await
                .map_err(refusal)?;
            let one: ScanPage = serde_json::from_value(answer).map_err(|e| {
                SourceError::Invalid(format!("the agent's answer is not a scan page: {e}"))
            })?;
            let next = one.next;
            let scan = one.scan.clone();
            pages.push(one);
            match next {
                None => break,
                Some(offset) => {
                    ask.page = Some(PageRef { scan, offset });
                }
            }
        }
        let mut inventory = page::join(pages).map_err(|e| SourceError::Invalid(e.to_string()))?;
        // An agent that does not say what it carries out in place offers nothing.
        inventory.in_place.get_or_insert_with(InPlaceOffer::default);
        Ok(inventory)
    }

    fn verbs(&self, kind: &str) -> Vec<Verb> {
        match kind {
            kinds::CONTAINER | kinds::STACK => NODE_VERBS.to_vec(),
            kinds::UNIT => UNIT_VERBS.to_vec(),
            _ => Vec::new(),
        }
    }

    fn verbs_from_place(&self) -> bool {
        true
    }

    fn not_offered(&self, kind: &str, verb: Verb, allows: &str) -> String {
        match allows {
            "off" | "read" if !verb.read_only() => CONTROL_OFF.to_owned(),
            "off" => READ_OFF.to_owned(),
            "read" | "control" => cannot_here(kind, verb),
            _ => NOT_SAID.to_owned(),
        }
    }

    fn not_offered_by(&self, kind: &str, verb: Verb, offer: &InPlaceOffer) -> String {
        let allowed = offer.allows == "control" || (offer.allows == "read" && verb.read_only());
        if offer.unsigned && allowed {
            return NO_CERTIFICATE.to_owned();
        }
        if offer.unlogged && offer.allows == "control" && !verb.read_only() {
            return NO_STATE_DIR.to_owned();
        }
        self.not_offered(kind, verb, &offer.allows)
    }

    async fn act(
        &self,
        workspace: WorkspaceId,
        id: &str,
        action: &Action,
    ) -> Result<Value, SourceError> {
        if !IN_PLACE.contains(&action.verb) {
            return Err(SourceError::Unsupported(format!(
                "a server's agent does not carry out `{}` in place",
                action.verb.as_str()
            )));
        }
        if action.resource.is_empty() {
            return Err(SourceError::Internal(
                "the action names no adopted object".into(),
            ));
        }
        let link = self.place(workspace, id).await?;
        let payload = serde_json::to_value(ActRequest {
            resource: action.resource.clone(),
            args: action.args.clone(),
        })
        .map_err(|e| SourceError::Internal(e.to_string()))?;
        let mut cx = CallContext::new().with_timeout(ACT_TIMEOUT);
        if let Some(principal) = &action.principal {
            cx = cx.with_principal(principal.clone());
        }
        // Only a verb that changes what runs needs the confirmed plan.
        if !action.verb.read_only()
            && let Some(plan) = &action.plan
        {
            cx = cx.with_plan(plan.clone());
        }
        let command = action.verb.command();
        // The caller's key makes a retry the same act: the agent answers it from its record.
        let key = action.key.as_deref().map_or_else(
            || fresh_key("act"),
            |key| IdempotencyKey::derived(&format!("discovery-act:{key}")),
        );
        link.call_for(&command, payload, key, &cx)
            .await
            .map_err(|e| act_refusal(&command, e))
    }

    async fn sync_aliases(
        &self,
        workspace: WorkspaceId,
        id: &str,
        aliases: &AliasMap,
        plan: &str,
        principal: Option<&str>,
    ) -> Result<Synced, SourceError> {
        aliases
            .validate()
            .map_err(|e| SourceError::Internal(format!("the alias map is not valid: {e}")))?;
        let link = self.place(workspace, id).await?;
        let payload =
            serde_json::to_value(aliases).map_err(|e| SourceError::Internal(e.to_string()))?;
        let mut cx = CallContext::new()
            .with_plan(plan)
            .with_timeout(ALIASES_TIMEOUT);
        if let Some(principal) = principal {
            cx = cx.with_principal(principal);
        }
        link.call_for(ALIASES_COMMAND, payload, fresh_key("aliases"), &cx)
            .await
            .map(|answer| synced(&answer))
            .map_err(|e| act_refusal(ALIASES_COMMAND, e))
    }

    fn online_events(&self) -> &'static [&'static str] {
        &[LINKED_EVENT]
    }

    fn came_online(&self, event_type: &str, payload: &Value) -> Option<PlaceOnline> {
        if event_type != LINKED_EVENT {
            return None;
        }
        // A platform target (no workspace) is no workspace's place.
        let workspace = payload.get("workspace")?.as_str()?.parse().ok()?;
        let id = payload.get("target")?.as_str().filter(|t| !t.is_empty())?;
        let session = payload.get("boot")?.as_str().filter(|b| !b.is_empty())?;
        Some(PlaceOnline {
            workspace,
            id: id.to_owned(),
            session: session.to_owned(),
        })
    }
}

/// The plugin.
#[derive(Default)]
pub struct NodeDiscoveryPlugin;

impl NodeDiscoveryPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for NodeDiscoveryPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let directory = r.require::<TargetDirectory>(MANIFEST.id)?;
        let source = NodeSource::new(directory.clone());
        r.require::<Sources>(MANIFEST.id)?
            .register(Arc::new(source));
        // What an agent says changed on its server is said into the slot the platform scans
        // from, when the server composes both.
        if let (Some(sinks), Some(changes)) = (r.get::<NodeSinks>(), r.get::<Changes>()) {
            sinks.add(Arc::new(changes::ChangeSink::new(directory, changes)));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

mod changes;

#[cfg(test)]
mod tests;
