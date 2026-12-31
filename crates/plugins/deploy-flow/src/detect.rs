//! `deploy-flow.detect` (spec 083 plan §4): what a repository is and what a deploy of it would
//! need, without creating anything outside the flow's own record. The repository is located and
//! read through the `RepoReader` slot (the workspace's connections, or anonymously for a public
//! one); `ever-one-build-detect` reads at most 40 files and 2 MiB within 10 s; the target's
//! capabilities come from the `compute.targets.capabilities` action, run as the person who asked.

use std::future::Future;
use std::time::Duration;

use ever_one_build_api::{BuildExecutors, BuilderInfo, BuilderTier};
use ever_one_build_detect::{
    Analysis, BudgetTree, Builder, FileTree, Options, RemoteTree, analyze,
};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::Builds;
use ever_one_image_registry_api::Reference;
use ever_one_plugin_api::ActionContext;
use ever_one_preflight_api::{Finding, Level, Next};
use ever_one_vcs_api::{LocatedRepo, ReadCx, RepoLocator, Visibility};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Deps;
use crate::errors::{self, from_host};

mod document;
pub(crate) mod stack;

pub(crate) use stack::PortValues;

/// The longest repository address or image reference.
pub(crate) const ADDRESS_MAX: usize = 512;
/// The most port variables a detection is given ([`PortValues`]).
const PORT_VALUES_MAX: usize = 32;
/// The longest value of one: a port, or the address a port is published on.
const PORT_VALUE_MAX: usize = 255;
/// The branches a detection lists.
const BRANCHES_MAX: usize = 100;
/// The bound on one whole detection: the locate, the ref, the listing, the bounded read and the
/// target's capabilities together (each has its own, shorter bound too).
pub(crate) const DETECT_DEADLINE: Duration = Duration::from_secs(60);

/// What detection is asked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DetectInput {
    /// A repository address (`https://host/owner/name`, `host:owner/name`, `owner/name` with
    /// `host`) or an image reference (`registry/name:tag`, `…@sha256:…`).
    pub(crate) repository: String,
    /// The Git host's provider id, when the address does not name one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host: Option<String>,
    /// A connection of the workspace to read through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection: Option<String>,
    /// A branch, tag or commit (default: the default branch).
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub(crate) git_ref: Option<String>,
    /// The directory to deploy, in a repository with several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) root: Option<String>,
    /// The port, when the person knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) port: Option<u16>,
    /// The target to check compatibility against (`tgt_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    /// How to build it in place of the detector's choice: `dockerfile`, `detect` or `static`, one
    /// of the detection's `builders` ("Change" on Detected). Not for an image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) builder: Option<String>,
    /// Where the request came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) surface: Option<String>,
    /// The values of the variables a stack's `ports` entries take, for this detection only
    /// ([`PortValues`]): never serialized, so never in the flow's stored input, its identity or
    /// the audit.
    #[serde(default, skip_serializing)]
    pub(crate) port_values: PortValues,
}

/// The detect input's properties (shared with `deploy-flow.plan`, which detects inline).
pub(crate) fn input_properties() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "repository": { "type": "string", "minLength": 1, "maxLength": ADDRESS_MAX,
            "description": "A repository address (https://host/owner/name, host:owner/name, or owner/name with `host`), or an image reference (registry/name:tag or …@sha256:…)." },
        "host": { "type": "string", "minLength": 1, "maxLength": 64, "description": "The Git host (`github`, `gitlab`, …) when the address does not say." },
        "connection": { "type": "string", "maxLength": 64, "description": "A Git connection of the workspace to read through (con_…); default: the workspace's own, then anonymously." },
        "ref": { "type": "string", "minLength": 1, "maxLength": 255, "description": "A branch, tag or commit (default: the default branch)." },
        "root": { "type": "string", "maxLength": 255, "description": "The directory to deploy, in a repository with several." },
        "port": { "type": "integer", "minimum": 1, "maximum": 65535, "description": "The port the app listens on, when you know it. For a stack, the port of the service to reach: one a service publishes (8080 in \"8080:3000\"), else one it listens on (3000)." },
        "target": { "type": "string", "maxLength": 64, "description": "A target to check compatibility against (tgt_…)." },
        "builder": { "type": "string", "enum": ["dockerfile", "detect", "static"], "description": "How to build it in place of the detector's choice: `dockerfile` (the directory's Dockerfile), `detect` (from its language) or `static` (the static server). One of the detection's `builders`; the kind, the commands and the port follow it. Not for an image." },
        "surface": { "type": "string", "enum": ["console", "cli", "api", "mcp", "assistant"], "description": "Where the request comes from (default api)." },
        "port_values": { "type": "object", "maxProperties": PORT_VALUES_MAX, "writeOnly": true,
            "additionalProperties": { "type": "string", "maxLength": PORT_VALUE_MAX },
            "description": "A stack's port variables (the answer to `set_port_values`): the values of the variables its `ports` entries take (`\"${WEB_PORT}:8080\"`), by name. Used for this detection only and never kept or shown again: the detection keeps the resulting port and which source gave it. A name no `ports` entry takes is ignored, and so is an empty value; spaces around a value are dropped; a variable left out takes the repository's `.env`, then the file's default, then the sample file. Write-only, as a create's `values` are: the assistant is not offered them, and chooses the stack's service to reach with `port`." }
    }) else {
        return serde_json::Map::new();
    };
    map
}

/// Whether `s` names an image rather than a repository.
pub(crate) fn looks_like_image(s: &str) -> bool {
    let s = s.trim();
    if s.contains("://") || s.starts_with("git@") || !s.contains('/') {
        return false;
    }
    if s.contains("@sha256:") {
        return true;
    }
    let first = s.split('/').next().unwrap_or_default();
    let last = s.rsplit('/').next().unwrap_or_default();
    let registry = first.contains('.') || first.contains(':') || first == "localhost";
    registry && last.contains(':')
}

/// Whether `s` is an image reference in the registries contract's grammar ([`Reference`]:
/// `[host[:port]/]path[:tag][@algorithm:hex]`, lowercase path parts, a digest as long as its
/// algorithm's), in printable ASCII with no space: no scheme, no user, no token and no `@` but
/// a digest's. An image a detection is asked for ([`asked_image`]) and a stack's image are kept
/// only as one, so no secret ever reaches the flow's record or a spec (an allow-list, not a
/// check for a `@` before the first `/`).
pub(crate) fn is_reference(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_graphic()) && s.parse::<Reference>().is_ok()
}

/// Whether `s` is a commit id or an abbreviation of one (7 to 64 lower-case hex digits).
fn is_commit_like(s: &str) -> bool {
    (7..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What kind of ref `git_ref` is (spec 083 plan §5's source block): a `branch` when it is the
/// default branch or in the full branch listing, a `commit` when it is the resolved commit (or
/// its abbreviation), else a `tag`, but only when the listing is complete. `None` when the
/// listing failed and nothing else tells: the caller says so instead of guessing.
pub(crate) fn ref_kind(
    git_ref: &str,
    default_branch: &str,
    listing: Option<&[String]>,
    commit: Option<&str>,
) -> Option<&'static str> {
    if git_ref == default_branch || listing.is_some_and(|b| b.iter().any(|n| n == git_ref)) {
        return Some("branch");
    }
    if is_commit_like(git_ref) && commit.is_some_and(|c| c.starts_with(git_ref)) {
        return Some("commit");
    }
    listing.map(|_| "tag")
}

/// Runs `work` within `deadline`; past it, the host is reported slow.
///
/// # Errors
/// `work`'s, or `host_unavailable` past the deadline.
pub(crate) async fn bounded<T>(
    deadline: Duration,
    work: impl Future<Output = Result<T, OneError>>,
) -> Result<T, OneError> {
    tokio::time::timeout(deadline, work)
        .await
        .unwrap_or_else(|_| {
            Err(errors::refuse(
                errors::Reason::HostUnavailable,
                &format!(
                    "detection took longer than {} s: the Git host is slow; try again",
                    deadline.as_secs()
                ),
            ))
        })
}

fn finding_json(f: &Finding) -> Value {
    serde_json::to_value(f).unwrap_or(Value::Null)
}

/// A detector's finding as the pre-flight contract says it. The detector has types of its own, so
/// the builds (H11) and the resource model (H42) use it without this contract; here,
/// where the flow reads a detection, is the one place a detection is mapped to it. The CLI's local
/// detection (`ever-one deploy --dir`, `deploy_flow_cli::detect_dir`) answers the detector's own
/// wire, unmapped, which reads the same today.
fn contract_finding(f: &ever_one_build_detect::Finding) -> Finding {
    let mut out = Finding::new(
        f.check.clone(),
        f.code.clone(),
        contract_level(f.level),
        f.subject.clone(),
        f.fix.clone(),
    );
    out.next = f.next.map(contract_next);
    out
}

const fn contract_level(level: ever_one_build_detect::Level) -> Level {
    match level {
        ever_one_build_detect::Level::Blocker => Level::Blocker,
        ever_one_build_detect::Level::Warning => Level::Warning,
        ever_one_build_detect::Level::Info => Level::Info,
    }
}

const fn contract_next(next: ever_one_build_detect::Next) -> Next {
    match next {
        ever_one_build_detect::Next::SetVariable => Next::SetVariable,
        ever_one_build_detect::Next::PickPort => Next::PickPort,
        ever_one_build_detect::Next::PickRoot => Next::PickRoot,
        ever_one_build_detect::Next::SetBuild => Next::SetBuild,
        ever_one_build_detect::Next::Ready => Next::Ready,
    }
}

/// `analysis` as a detection document: its findings and next actions in the contract's types
/// ([`contract_finding`]), which the plan reads back as pre-flight findings.
fn analysis_doc(analysis: &Analysis) -> Result<Value, OneError> {
    let mut doc = serde_json::to_value(analysis).map_err(OneError::internal)?;
    let findings: Vec<Finding> = analysis.findings.iter().map(contract_finding).collect();
    let next: Vec<Next> = analysis
        .next_actions
        .iter()
        .copied()
        .map(contract_next)
        .collect();
    doc["findings"] = serde_json::to_value(findings).map_err(OneError::internal)?;
    doc["next_actions"] = serde_json::to_value(next).map_err(OneError::internal)?;
    Ok(doc)
}

/// A stack's next actions in the document's `next_actions`: what its blockers (`findings`) ask
/// for next, never `ready` beside one, and the plan's too, since the plan plans
/// the stack ([`crate::actions::next_actions`]). The detector's `pick_port` goes when the stack
/// has a `primary`: the plan routes to the primary's port, so no port is left to pick, unless a
/// finding that keeps the detection from `ready` asks for it (the detector's, by its one rule
/// [`ever_one_build_detect::keeps_from_ready`], or a blocker of the stack's). `ready` when nothing
/// is left, as the detector and the plan say it.
fn stack_next_actions(
    doc: &mut Value,
    detector: &[ever_one_build_detect::Finding],
    findings: &[Finding],
    primary: Option<&str>,
) {
    let pick_port = Next::PickPort.as_str();
    let port_asked = detector
        .iter()
        .filter(|f| ever_one_build_detect::keeps_from_ready(f))
        .any(|f| f.next.map(ever_one_build_detect::Next::as_str) == Some(pick_port));
    let asked = stack::blockers_next(findings);
    let Some(list) = doc["next_actions"].as_array_mut() else {
        return;
    };
    if primary.is_some() && !port_asked && !asked.contains(&pick_port) {
        list.retain(|v| v != pick_port);
    }
    if !asked.is_empty() {
        list.retain(|v| v != Next::Ready.as_str());
    }
    for code in asked {
        if !list.iter().any(|v| v == code) {
            list.push(json!(code));
        }
    }
    if list.is_empty() {
        list.push(json!(Next::Ready.as_str()));
    }
}

/// The stack file's name (`compose.yaml`, …): the stack's build reads it from the source's root
/// directory, which is the detection's root ([`ever_one_build_detect::StackFiles::compose`] is
/// its path from the repository's root, always directly in that root).
fn stack_file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The builder a detect input asks for, as the detector takes it.
///
/// # Errors
/// `invalid_input` for a name that is not `dockerfile`, `detect` or `static` (the schema refuses
/// it first; a flow's stored input is read here too).
fn builder_asked(asked: Option<&str>) -> Result<Option<Builder>, OneError> {
    asked
        .map(|b| match b {
            "dockerfile" => Ok(Builder::Dockerfile),
            "detect" => Ok(Builder::Detect),
            "static" => Ok(Builder::Static),
            _ => Err(errors::invalid(
                "`builder` is `dockerfile`, `detect` or `static`",
            )),
        })
        .transpose()
}

/// The detection of an image: nothing to read; the port is the person's or asked for.
fn image(input: &DetectInput) -> Value {
    let digest = input.repository.contains("@sha256:");
    let next: Vec<&str> = if input.port.is_some() {
        vec!["ready"]
    } else {
        vec!["pick_port"]
    };
    json!({
        "found": true,
        "source": { "image": input.repository.trim(), "pinned": digest },
        "kind": "image",
        "builder": "image",
        "framework": null,
        "port": input.port,
        "plan": {},
        "variables": [],
        "wants": [],
        "roots": [],
        "findings": [],
        "next_actions": next,
        "evidence": [{ "file": "", "decided": "an image reference: nothing to build", "part": "kind" }],
    })
}

/// The detection of a repository nothing of the workspace can read.
fn not_found(input: &DetectInput) -> Value {
    let finding = Finding::blocker(
        "source.access",
        "source.private",
        input.repository.trim(),
        "Not found, or private: connect the Git host that holds it, then detect again.",
    )
    .with_next(Next::ConnectGit);
    json!({
        "found": false,
        "source": { "address": input.repository.trim() },
        "kind": null,
        "builder": null,
        "framework": null,
        "port": null,
        "variables": [],
        "wants": [],
        "roots": [],
        "findings": [finding_json(&finding)],
        "next_actions": ["connect_git"],
        "evidence": [],
    })
}

fn source_json(
    repo: &LocatedRepo,
    git_ref: &str,
    ref_kind: Option<&str>,
    commit: Option<&str>,
) -> Value {
    json!({
        "host": repo.repo.host,
        "repo": repo.repo.full_name(),
        "connection": repo.connection,
        "visibility": repo.visibility,
        "default_branch": repo.default_branch,
        "ref": git_ref,
        "ref_kind": ref_kind,
        "commit": commit,
        "html_url": repo.html_url,
    })
}

/// What a deploy asks of the target it runs on (spec 083 plan §4 step 10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Needs {
    /// It is built (a build command, the Dockerfile or detector builder, or a stack's service
    /// with a build).
    pub(crate) build: bool,
    /// It has a route: a stack's services, or a port, for which the plan makes a route. An app
    /// with no port (a worker) has nothing to expose.
    pub(crate) public_ingress: bool,
    /// A stack, whose data lives on volumes.
    pub(crate) volumes: bool,
}

impl Needs {
    /// What the detection document `doc` (a detection's, or a flow's recorded one) asks.
    pub(crate) fn of(doc: &Value) -> Self {
        let kind = doc["kind"].as_str();
        let stack = kind == Some("stack");
        // A stack is built when one of its services has a build (the stack strategy
        // builds those and pins the others' images).
        let services_build = stack
            && doc["services"]
                .as_array()
                .is_some_and(|s| s.iter().any(|s| s["build"].is_object()));
        Self {
            build: services_build
                || kind != Some("image")
                    && (doc["plan"]["build"].is_string()
                        || matches!(doc["builder"].as_str(), Some("dockerfile" | "detect"))),
            public_ingress: stack || (kind.is_some() && doc["port"].is_u64()),
            volumes: stack,
        }
    }
}

/// Whether a target with the capabilities `caps` builds.
pub(crate) fn builds(caps: &Value) -> bool {
    caps.get("build").is_some_and(|b| !b.is_null())
}

/// Whether one of `builders` builds for a target other than its own: a builder node or pool, an
/// attached cluster, an Ever-managed builder (H11 decision 2's tiers). A builder of the `target`
/// tier is a target's own build capacity, which builds for that target only: another target that
/// builds never builds for this one.
pub(crate) fn serves_other_targets(builders: &[BuilderInfo]) -> bool {
    builders.iter().any(|b| b.tier != BuilderTier::Target)
}

/// Whether the workspace's builds run off its targets ([`built_elsewhere`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OffTargets {
    /// A builder off the targets serves the workspace: a target that does not build is built for.
    Yes,
    /// None does: a target that does not build lacks the build.
    No,
    /// None said so, and an executor did not answer: whether one serves
    /// the workspace is not known now, so a target that does not build is told so, never refused.
    Unknown,
}

/// Whether the workspace's builds run off its targets: the builders' slot
/// is filled (no deploy of a Git kind builds otherwise: `pipeline.no_builder`), and an executor
/// offers the workspace a builder that serves other targets. When none does and an executor
/// could not tell now, it is not known.
pub(crate) async fn built_elsewhere(deps: &Deps, workspace: WorkspaceId) -> OffTargets {
    builds_off_targets(&deps.builds, &deps.executors, workspace).await
}

/// How long an executor is given to list its builders: one that takes longer
/// did not answer, so a hung executor holds up neither the targets list nor the detection.
pub(crate) const BUILDERS_DEADLINE: Duration = Duration::from_secs(5);

/// [`built_elsewhere`] over the two slots it reads. Each executor that did not answer is logged,
/// by kind and why: the note says only that one did not.
async fn builds_off_targets(
    builds: &Builds,
    executors: &BuildExecutors,
    workspace: WorkspaceId,
) -> OffTargets {
    if builds.builder().is_err() {
        return OffTargets::No;
    }
    let (builders, unanswered) = builders_in_time(executors, workspace, BUILDERS_DEADLINE).await;
    for (executor, why) in &unanswered {
        tracing::warn!(
            executor = %executor,
            error = %why,
            "deploy-flow: an executor did not list its builders"
        );
    }
    if serves_other_targets(&builders) {
        OffTargets::Yes
    } else if unanswered.is_empty() {
        OffTargets::No
    } else {
        OffTargets::Unknown
    }
}

/// Every executor's builders for `workspace`, each executor asked at once and given `deadline`,
/// and those that did not answer in time or could not tell (by kind, with why). An executor that
/// hangs is left behind once its time is up: its task ends there, and the others' answers count.
async fn builders_in_time(
    executors: &BuildExecutors,
    workspace: WorkspaceId,
    deadline: Duration,
) -> (Vec<BuilderInfo>, Vec<(String, String)>) {
    let asked: Vec<_> = executors
        .kinds()
        .into_iter()
        .filter_map(|kind| {
            let executor = executors.get(&kind)?;
            let listing = tokio::spawn(async move {
                tokio::time::timeout(deadline, executor.builders(workspace)).await
            });
            Some((kind, listing))
        })
        .collect();
    let mut builders = Vec::new();
    let mut unanswered = Vec::new();
    for (kind, listing) in asked {
        let why = match listing.await {
            Ok(Ok(Ok(listed))) => {
                builders.extend(listed);
                continue;
            }
            Ok(Ok(Err(e))) => e.to_string(),
            Ok(Err(_elapsed)) => format!("no answer within {} s", deadline.as_secs()),
            Err(e) => format!("its listing stopped: {e}"),
        };
        unanswered.push((kind, why));
    }
    (builders, unanswered)
}

/// What a target with the capabilities `caps` lacks for a deploy that `needs` it: each item as
/// `{ item, ok: false, why }`, none when it runs there. A target that does not build lacks the
/// build only when the workspace has no builder off its targets ([`built_elsewhere`]; spec 083
/// plan §3); otherwise that is said only, `ok: true`, and so is a build that
/// an executor's silence leaves unknown. The chosen target's lacks
/// ([`compatibility`]) and each target's (`deploy-flow.targets`) are this one answer.
pub(crate) fn lacks(caps: &Value, needs: Needs, elsewhere: OffTargets) -> Vec<Value> {
    let mut items = Vec::new();
    if needs.build && !builds(caps) {
        items.push(match elsewhere {
            OffTargets::Yes => json!({ "item": "build", "ok": true,
                "why": "the target does not build: the image is built on the workspace's builders, and pulled here" }),
            OffTargets::Unknown => json!({ "item": "build", "ok": true,
                "why": "the target does not build, and a builder of the workspace did not answer just now: whether one builds for it is not known. If none does, the deploy's build fails; look at the targets again in a moment to know" }),
            OffTargets::No => json!({ "item": "build", "ok": false,
                "why": "nothing builds it: the target does not build, and the workspace has no builder of its own or managed for it" }),
        });
    }
    if needs.public_ingress && caps["public_ingress"] == Value::Bool(false) {
        items.push(json!({ "item": "public_ingress", "ok": false,
            "why": "the target has no public address: the app is reached inside the network only" }));
    }
    if needs.volumes && caps["volumes"] == "none" {
        items.push(json!({ "item": "volumes", "ok": false,
            "why": "the target keeps no volumes: a stack's data would not survive a restart" }));
    }
    items
}

/// What a target lacks for this deploy (spec 083 plan §4 step 10).
pub(crate) async fn compatibility(
    deps: &Deps,
    cx: &ActionContext,
    target: Option<&str>,
    needs: Needs,
) -> Value {
    let Some(target) = target else {
        return json!({ "target": null, "checked": false, "items": [] });
    };
    let answer = ever_one_plugin_api::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "compute.targets.capabilities",
        json!({ "target": target }),
    )
    .await;
    let caps = match answer {
        Ok(v) => v["capabilities"].clone(),
        Err(OneError::NotFound(_)) => {
            return json!({ "target": target, "checked": true, "items": [
                { "item": "target", "ok": false, "why": "no such target in this workspace" }
            ] });
        }
        Err(_) => {
            return json!({ "target": target, "checked": false, "items": [],
                           "why": "the target's capabilities could not be read" });
        }
    };
    // The builders are asked only when this target does not build (and `lacks` reads the answer
    // only then).
    let elsewhere = if needs.build && !builds(&caps) {
        built_elsewhere(deps, cx.workspace).await
    } else {
        OffTargets::Yes
    };
    json!({ "target": target, "checked": true, "items": lacks(&caps, needs, elsewhere) })
}

/// Detects what `input` names, for `cx`'s workspace; the detection document (spec decision 2),
/// within [`DETECT_DEADLINE`].
///
/// # Errors
/// [`OneError::Invalid`] for an address no host recognises or an image that is not an image
/// reference; [`OneError::NotFound`] for a named connection the workspace does not have; the
/// host's failures and a detection past its deadline as refusals.
pub(crate) async fn run(
    deps: &Deps,
    cx: &ActionContext,
    input: &DetectInput,
) -> Result<Value, OneError> {
    let address = input.repository.trim();
    if address.is_empty() || address.len() > ADDRESS_MAX {
        return Err(errors::invalid("`repository` is 1 to 512 characters"));
    }
    if looks_like_image(address) {
        return asked_image(input, address);
    }
    bounded(DETECT_DEADLINE, repository(deps, cx, input, address)).await
}

/// The detection of the image `input` names (`address`, its `repository` trimmed): refused,
/// quoting nothing of it, unless it is an image reference ([`is_reference`]), and with a `builder`,
/// since an image is never built.
fn asked_image(input: &DetectInput, address: &str) -> Result<Value, OneError> {
    if !is_reference(address) {
        return Err(errors::invalid(
            "an image is an image reference only: an optional registry host and port, then lowercase path parts, and a tag or a digest (registry.example.com/team/app:1), with no scheme, user or token; give the registry's credentials to the workspace",
        ));
    }
    if input.builder.is_some() {
        return Err(errors::invalid(
            "an image is run as it is and never built: `builder` is for a repository",
        ));
    }
    Ok(image(input))
}

/// The detection of a repository.
#[allow(
    clippy::too_many_lines,
    reason = "locate, ref, listing, read, compatibility: one detection, in order"
)]
async fn repository(
    deps: &Deps,
    cx: &ActionContext,
    input: &DetectInput,
    address: &str,
) -> Result<Value, OneError> {
    let locator = RepoLocator {
        address: address.to_owned(),
        host: input.host.clone(),
        connection: input.connection.clone(),
    };
    // The person's own principal: the workspace's connections serve them only when they may
    // read them (`sources:read`); otherwise the repository is read anonymously.
    let rcx = ReadCx {
        workspace: cx.workspace,
        principal: cx.principal.clone(),
    };
    let Some(located) = deps
        .reader
        .locate(&rcx, &locator)
        .await
        .map_err(from_host)?
    else {
        return Ok(not_found(input));
    };
    let git_ref = input
        .git_ref
        .clone()
        .unwrap_or_else(|| located.default_branch.clone());
    let commit = deps
        .reader
        .resolve_ref(&rcx, &located, &git_ref)
        .await
        .map_err(from_host)?;
    // The full listing decides what the ref is; only its first names are shown. A listing that
    // fails is said (a warning), never read as "not a branch".
    let listing: Option<Vec<String>> = deps
        .reader
        .branches(&rcx, &located)
        .await
        .ok()
        .map(|b| b.into_iter().map(|r| r.name).collect());
    let kind_of_ref = ref_kind(
        &git_ref,
        &located.default_branch,
        listing.as_deref(),
        commit.as_deref(),
    );
    let branches: Vec<String> = listing
        .unwrap_or_default()
        .into_iter()
        .take(BRANCHES_MAX)
        .collect();
    let Some(commit) = commit else {
        let finding = Finding::blocker(
            "source.ref",
            "source.ref_missing",
            &git_ref,
            "The repository has no such branch, tag or commit: pick one of its branches.",
        );
        return Ok(json!({
            "found": true,
            "source": source_json(&located, &git_ref, None, None),
            "default_branch": located.default_branch,
            "branches": branches,
            "kind": null, "builder": null, "framework": null, "port": null,
            "variables": [], "wants": [], "roots": [],
            "findings": [finding_json(&finding)],
            "next_actions": [],
            "evidence": [],
        }));
    };
    let tree = RemoteTree::new(deps.reader.clone(), rcx.clone(), located.clone(), &commit);
    let options = Options {
        root: input.root.clone(),
        port: input.port,
        builder: builder_asked(input.builder.as_deref())?,
        ..Options::default()
    };
    let mut doc = examine(&tree, &deps.presets, &options, input).await?;
    let compat = if doc["app_document"].is_object() {
        json!({"target": input.target, "checked": false, "items": [],
            "why":"Check the App document against a target report before installation."})
    } else {
        compatibility(deps, cx, input.target.as_deref(), Needs::of(&doc)).await
    };
    doc["found"] = Value::Bool(true);
    doc["source"] = source_json(&located, &git_ref, kind_of_ref, Some(&commit));
    if kind_of_ref.is_none() {
        let warning = Finding::warning(
            "source.ref",
            "source.ref_kind_unknown",
            &git_ref,
            "The repository's branches could not be listed: this ref is planned as a branch. Give a branch it has, or a full commit id.",
        );
        if let Some(list) = doc["findings"].as_array_mut() {
            list.push(finding_json(&warning));
        } else {
            doc["findings"] = json!([finding_json(&warning)]);
        }
    }
    doc["default_branch"] = json!(located.default_branch);
    doc["branches"] = json!(branches);
    doc["compatibility"] = compat;
    if located.visibility == Visibility::Public && located.connection.is_none() {
        doc["evidence"]
            .as_array_mut()
            .map(|e| {
                e.push(json!({ "file": "", "decided": "read anonymously: a public repository needs no connection" }));
            })
            .unwrap_or_default();
    }
    Ok(doc)
}

/// Recheck the commit that will actually be handed to the build. A branch
/// may acquire an App document after planning or while a program waits.
pub(crate) async fn check_build_source(
    tree: &RemoteTree,
    root: Option<&str>,
) -> Result<(), OneError> {
    let budget = BudgetTree::new(tree, ever_one_build_detect::Budget::default());
    let listing = budget
        .list(analyze::TREE_LIMIT)
        .await
        .map_err(|error| match error {
            ever_one_build_detect::TreeError::Source(e) => from_host(e),
            _ => OneError::invalid("Cannot verify the repository listing before deployment"),
        })?;
    if document::first(&budget, &listing, root).await?.is_some() {
        return Err(OneError::invalid(
            "An App document may govern the current commit. Run the deployment plan again and review .works/works.yml.",
        ));
    }
    Ok(())
}

async fn examine(
    tree: &dyn FileTree,
    presets: &[ever_one_build_detect::Preset],
    options: &Options,
    input: &DetectInput,
) -> Result<Value, OneError> {
    let budget = BudgetTree::new(tree, options.budget);
    let listing = budget.list(analyze::TREE_LIMIT).await;
    if let Ok(files) = &listing
        && let Some(mut doc) = document::first(&budget, files, options.root.as_deref()).await?
    {
        doc["read"] = serde_json::to_value(budget.stats()).map_err(OneError::internal)?;
        return Ok(doc);
    }
    let analysis: Analysis = analyze::listed(&budget, listing, presets, options)
        .await
        .map_err(|e| match e {
            ever_one_build_detect::TreeError::Source(e) => from_host(e),
            other => OneError::internal(other),
        })?;
    let mut doc = analysis_doc(&analysis)?;
    // A stack's file, its services, its primary and its `stack.*` findings; its
    // `port` stays the one asked: the plan routes to the primary's own port.
    if let Some(files) = &analysis.stack_files {
        doc["stack_file"] = json!(stack_file_name(&files.compose));
    }
    let stack = stack::read(
        tree,
        &analysis,
        options.budget,
        &input.port_values,
        input.port,
    )
    .await?;
    if let Some(stack) = stack {
        doc["services"] = serde_json::to_value(&stack.services).map_err(OneError::internal)?;
        doc["primary"] = json!(stack.primary);
        if let Some(list) = doc["findings"].as_array_mut() {
            list.extend(stack.findings.iter().map(finding_json));
        }
        stack_next_actions(
            &mut doc,
            &analysis.findings,
            &stack.findings,
            stack.primary.as_deref(),
        );
        // What the document says was read counts the stack's files too: one budget for both.
        doc["read"] = serde_json::to_value(stack::read_in_all(&analysis.read, &stack.read))
            .map_err(OneError::internal)?;
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use ever_one_build_api::{
        Assignment, BuildExecutor, BuildExecutors, BuildHandle, BuildJob, BuilderInfo, BuilderTier,
        EventPage, ExecutorError,
    };
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::pipeline::Builds;

    use super::{
        DetectInput, Needs, OffTargets, analysis_doc, builds_off_targets, contract_finding,
        contract_level, contract_next, lacks, looks_like_image, ref_kind, serves_other_targets,
    };

    /// The detector's findings reach the flow as the pre-flight contract's, field
    /// for field, and a detection document reads on the wire as the detector's own analysis does.
    #[test]
    fn the_detectors_findings_reach_the_flow_as_the_contracts() {
        use ever_one_build_detect::{Analysis, Finding, Level, Next};
        // Every level and every code: each list is declared with its enum, so a variant added to
        // the detector is met here.
        for level in Level::ALL {
            assert_eq!(
                serde_json::to_value(contract_level(level)).unwrap(),
                serde_json::to_value(level).unwrap()
            );
        }
        for next in Next::ALL {
            assert_eq!(contract_next(next).as_str(), next.as_str());
        }
        let unreadable = Finding::warning("detect.manifest_unreadable", "package.json", "check it")
            .with_next(Next::SetBuild);
        let plain = Finding::info("detect.tree_truncated", "repository", "a smaller folder");
        for f in [&unreadable, &plain] {
            let mapped = contract_finding(f);
            assert_eq!(
                serde_json::to_value(&mapped).unwrap(),
                serde_json::to_value(f).unwrap()
            );
            assert_eq!(mapped.check, "detect");
        }
        let analysis = Analysis {
            findings: vec![unreadable, plain],
            next_actions: vec![Next::SetBuild, Next::PickPort],
            ..Analysis::default()
        };
        assert_eq!(
            analysis_doc(&analysis).unwrap(),
            serde_json::to_value(&analysis).unwrap()
        );
    }

    #[test]
    fn images_and_repositories_are_told_apart() {
        for image in [
            "ghcr.io/acme/shop:1.4",
            "registry.example.com:5000/team/app:latest",
            "localhost/app:dev",
            "acme/shop@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(looks_like_image(image), "{image}");
        }
        for repo in [
            "https://github.com/acme/shop",
            "git@github.com:acme/shop.git",
            "github:acme/shop",
            "acme/shop",
            "github.com/acme/shop",
            "shop",
        ] {
            assert!(!looks_like_image(repo), "{repo}");
        }
    }

    /// The default branch is a branch even when the listing failed or
    /// was cut short; a tag is said only from a complete listing.
    #[test]
    fn the_ref_kind_comes_from_the_full_listing_never_from_a_guess() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(ref_kind("main", "main", None, Some(sha)), Some("branch"));
        assert_eq!(
            ref_kind("main", "main", Some(&[]), Some(sha)),
            Some("branch")
        );
        let many: Vec<String> = (0..150).map(|i| format!("b{i}")).collect();
        assert_eq!(
            ref_kind("b140", "main", Some(&many), Some(sha)),
            Some("branch"),
            "past the first 100 names"
        );
        assert_eq!(ref_kind(sha, "main", None, Some(sha)), Some("commit"));
        assert_eq!(ref_kind(&sha[..8], "main", None, Some(sha)), Some("commit"));
        // The controls: a complete listing without it is a tag; no listing, no guess.
        assert_eq!(
            ref_kind("v1.0", "main", Some(&many), Some(sha)),
            Some("tag")
        );
        assert_eq!(ref_kind("v1.0", "main", None, Some(sha)), None);
    }

    /// An image a detection is asked for is
    /// kept only as an image reference, in the registries contract's grammar as a stack's image
    /// is, not checked for a `@` before the first `/`. A
    /// user and a token before the host, a user before a digested image, a user and a token in
    /// the path, a digest shorter than its algorithm's and an uppercase path part each reach the
    /// image's branch and are refused, quoting nothing of them (a check for a `@` alone would
    /// keep the last three).
    /// The controls are kept as asked; an image is still never built.
    #[test]
    fn an_asked_image_is_kept_only_as_an_image_reference() {
        let digest = format!("sha256:{}", "0123456789abcdef".repeat(4));
        let asked = |repository: &str, builder: Option<&str>| {
            let input = DetectInput {
                repository: repository.into(),
                builder: builder.map(Into::into),
                ..DetectInput::default()
            };
            super::asked_image(&input, repository)
        };
        for refused in [
            "user:tok-0x88@registry.example.com/team/app:1".to_owned(),
            format!("me-0x89@ghcr.io/acme/app@{digest}"),
            "registry.example.com/deploy:tok-0x8a@x/app:1".to_owned(),
            "ghcr.io/acme/app@sha256:0123456789abcdef".to_owned(),
            "ghcr.io/Acme/app:1".to_owned(),
        ] {
            assert!(looks_like_image(&refused), "{refused}");
            let said = match asked(&refused, None) {
                Ok(doc) => panic!("{refused} is kept: {doc}"),
                Err(e) => e.to_string(),
            };
            for part in ["tok-0x8", "me-0x89", "Acme", "@x/"] {
                assert!(!said.contains(part), "{part} in {said}");
            }
        }
        for kept in [
            format!("ghcr.io/acme/app@{digest}"),
            "ghcr.io/acme/app:1".to_owned(),
            "registry.example.com:5000/team/app:latest".to_owned(),
            "localhost/app:dev".to_owned(),
        ] {
            let doc = asked(&kept, None).unwrap_or_else(|e| panic!("{kept}: {e}"));
            assert_eq!(doc["source"]["image"], kept.as_str());
        }
        assert!(asked("ghcr.io/acme/app:1", Some("static")).is_err());
    }

    /// One detection is bounded as a whole.
    #[tokio::test]
    async fn a_detection_past_its_deadline_is_refused() {
        let slow = super::bounded(Duration::from_millis(50), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok::<_, ever_one_core::OneError>(1)
        })
        .await;
        assert!(
            slow.as_ref()
                .is_err_and(|e| e.to_string().contains("longer than")),
            "{slow:?}"
        );
        let quick = super::bounded(Duration::from_millis(500), async {
            Ok::<_, ever_one_core::OneError>(1)
        })
        .await;
        assert_eq!(quick.ok(), Some(1), "the control: within the deadline");
    }

    #[test]
    fn the_input_names_ref_as_ref() {
        let input: DetectInput =
            serde_json::from_value(serde_json::json!({ "repository": "a/b", "ref": "dev" }))
                .unwrap();
        assert_eq!(input.git_ref.as_deref(), Some("dev"));
        assert!(
            serde_json::from_value::<DetectInput>(
                serde_json::json!({ "repository": "a/b", "x": 1 })
            )
            .is_err()
        );
    }

    /// Public ingress is a need only when there is a route. An
    /// app with a port (the plan routes it) lacks it on a target without public ingress; an app
    /// with none (a worker) does not, and nor does a target that has it. A stack always needs it
    /// (its services are routed), and a static site has the static server's port.
    #[test]
    fn public_ingress_is_needed_only_for_a_route() {
        let closed = json!({ "public_ingress": false, "build": { "builders": 1 } });
        let open = json!({ "public_ingress": true, "build": { "builders": 1 } });
        let items = |caps: &serde_json::Value, doc: serde_json::Value| -> Vec<String> {
            lacks(caps, Needs::of(&doc), OffTargets::No)
                .iter()
                .map(|i| i["item"].as_str().unwrap_or_default().to_owned())
                .collect()
        };
        let app = json!({ "kind": "app", "builder": "detect", "port": 3000 });
        assert_eq!(items(&closed, app.clone()), ["public_ingress"]);
        assert!(
            items(&open, app).is_empty(),
            "the control: a target with public ingress"
        );
        let worker = json!({ "kind": "app", "builder": "detect", "port": null });
        assert!(
            items(&closed, worker).is_empty(),
            "an app with no port has nothing to expose"
        );
        let stack = json!({ "kind": "stack", "port": null });
        assert_eq!(items(&closed, stack), ["public_ingress"]);
        let site = json!({ "kind": "static", "builder": "static", "port": 8080 });
        assert_eq!(items(&closed, site), ["public_ingress"]);
        // Nothing found asks nothing.
        assert!(items(&closed, json!({ "kind": null, "port": null })).is_empty());
    }

    /// What is built needs a target that builds when nothing else builds it; an image is run as
    /// it is.
    #[test]
    fn a_build_needs_a_target_that_builds_and_an_image_none() {
        let no_build = json!({ "public_ingress": true, "build": null });
        let built =
            |doc: serde_json::Value| !lacks(&no_build, Needs::of(&doc), OffTargets::No).is_empty();
        assert!(built(
            json!({ "kind": "app", "builder": "dockerfile", "port": 80 })
        ));
        assert!(built(
            json!({ "kind": "static", "builder": "static", "plan": { "build": "npm run build" }, "port": 8080 })
        ));
        assert!(!built(
            json!({ "kind": "static", "builder": "static", "port": 8080 })
        ));
        assert!(!built(
            json!({ "kind": "image", "builder": "detect", "port": 80 })
        ));
    }

    /// A stack is built when one of its services has a build (the stack strategy builds
    /// those and pins the others' images); a stack of images only is run as it is.
    #[test]
    fn a_stack_is_built_when_one_of_its_services_has_a_build() {
        let web = json!({ "name": "web", "build": { "context": "web" }, "ports": [] });
        let db = json!({ "name": "db", "image": "example.com/db:17", "ports": [] });
        let needs = |services: serde_json::Value| {
            Needs::of(&json!({ "kind": "stack", "builder": "stack", "port": null,
                "services": services }))
        };
        assert!(needs(json!([db.clone(), web])).build);
        assert!(!needs(json!([db])).build, "images only");
        assert!(!needs(json!([])).build, "no service");
    }

    /// Spec 083 plan §3: a target that does not build lacks the build only
    /// when nothing else builds it (no builder off the workspace's targets); otherwise it is said
    /// only (`ok: true`), and the target runs the deploy. Not known, as when an executor did not
    /// answer, it is said only too.
    #[test]
    fn the_build_is_a_lack_only_when_nothing_else_builds() {
        let no_build = json!({ "public_ingress": true, "build": null });
        let app = Needs::of(&json!({ "kind": "app", "builder": "detect", "port": 3000 }));
        let alone = lacks(&no_build, app, OffTargets::No);
        assert_eq!(alone.len(), 1, "{alone:?}");
        assert_eq!(
            (&alone[0]["item"], &alone[0]["ok"]),
            (&json!("build"), &json!(false))
        );
        let elsewhere = lacks(&no_build, app, OffTargets::Yes);
        assert_eq!(elsewhere.len(), 1, "{elsewhere:?}");
        assert_eq!(
            (&elsewhere[0]["item"], &elsewhere[0]["ok"]),
            (&json!("build"), &json!(true)),
            "said only"
        );
        let unknown = lacks(&no_build, app, OffTargets::Unknown);
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert_eq!(
            (&unknown[0]["item"], &unknown[0]["ok"]),
            (&json!("build"), &json!(true)),
            "said only"
        );
        assert!(
            unknown[0]["why"]
                .as_str()
                .is_some_and(|w| w.contains("did not answer")),
            "{unknown:?}"
        );
        // A target that builds lacks nothing, whatever the builders say.
        let building = json!({ "public_ingress": true, "build": { "engine": "fake" } });
        for elsewhere in [OffTargets::No, OffTargets::Yes, OffTargets::Unknown] {
            assert!(lacks(&building, app, elsewhere).is_empty(), "{elsewhere:?}");
        }
    }

    /// A build that is not known says what going ahead means (if no builder
    /// serves the target, the deploy's build fails) and how to know (look at the targets again).
    #[test]
    fn a_build_not_known_says_what_going_ahead_means() {
        let no_build = json!({ "public_ingress": true, "build": null });
        let app = Needs::of(&json!({ "kind": "app", "builder": "detect", "port": 3000 }));
        let unknown = lacks(&no_build, app, OffTargets::Unknown);
        let why = unknown[0]["why"].as_str().unwrap_or_default();
        for words in [
            "did not answer",
            "If none does, the deploy's build fails",
            "look at the targets again",
        ] {
            assert!(why.contains(words), "{words}: {why}");
        }
    }

    /// A target's own build capacity (a builder of the `target` tier)
    /// builds for that target only, so it never serves another; a builder node, an attached
    /// cluster or an Ever-managed builder does. No builder at all serves none.
    #[test]
    fn only_a_builder_off_the_targets_serves_another_target() {
        let builder = |tier| BuilderInfo {
            id: "b".into(),
            executor: "fake".into(),
            tier,
            arch: vec!["amd64".into()],
            slots: 1,
            isolated: false,
        };
        assert!(!serves_other_targets(&[]));
        assert!(!serves_other_targets(&[builder(BuilderTier::Target)]));
        for tier in [
            BuilderTier::Node,
            BuilderTier::Cluster,
            BuilderTier::Managed,
        ] {
            assert!(
                serves_other_targets(&[builder(BuilderTier::Target), builder(tier)]),
                "{tier:?}"
            );
        }
    }

    /// An executor that offers a builder node to every workspace, and runs nothing.
    struct OffersANode;

    #[async_trait::async_trait]
    impl BuildExecutor for OffersANode {
        fn kind(&self) -> &'static str {
            "offers-a-node"
        }

        async fn start(
            &self,
            _job: BuildJob,
            _on: &Assignment,
            _key: &str,
        ) -> Result<BuildHandle, ExecutorError> {
            Err(ExecutorError::Unsupported("start".into()))
        }

        async fn events(
            &self,
            _build: &BuildHandle,
            _after: u64,
        ) -> Result<EventPage, ExecutorError> {
            Err(ExecutorError::Unsupported("events".into()))
        }

        async fn cancel(&self, _build: &BuildHandle) -> Result<(), ExecutorError> {
            Err(ExecutorError::Unsupported("cancel".into()))
        }

        async fn builders(
            &self,
            _workspace: WorkspaceId,
        ) -> Result<Vec<BuilderInfo>, ExecutorError> {
            Ok(vec![BuilderInfo {
                id: "node-1".into(),
                executor: "offers-a-node".into(),
                tier: BuilderTier::Node,
                arch: vec!["amd64".into()],
                slots: 1,
                isolated: false,
            }])
        }
    }

    /// With no builds plugin installed (the builders' slot empty), nothing
    /// builds off the targets, whatever the executors offer: no deploy of a Git kind builds
    /// without that slot (`pipeline.no_builder`).
    #[tokio::test]
    async fn no_builders_slot_builds_off_the_targets_whatever_the_executors_offer() {
        let executors = BuildExecutors::new();
        executors.register(Arc::new(OffersANode));
        assert_eq!(
            builds_off_targets(&Builds::new(), &executors, WorkspaceId::new()).await,
            OffTargets::No
        );
    }

    /// An executor that cannot be reached: its builders are never listed.
    struct DoesNotAnswer;

    #[async_trait::async_trait]
    impl BuildExecutor for DoesNotAnswer {
        fn kind(&self) -> &'static str {
            "does-not-answer"
        }

        async fn start(
            &self,
            _job: BuildJob,
            _on: &Assignment,
            _key: &str,
        ) -> Result<BuildHandle, ExecutorError> {
            Err(ExecutorError::Unavailable("start".into()))
        }

        async fn events(
            &self,
            _build: &BuildHandle,
            _after: u64,
        ) -> Result<EventPage, ExecutorError> {
            Err(ExecutorError::Unavailable("events".into()))
        }

        async fn cancel(&self, _build: &BuildHandle) -> Result<(), ExecutorError> {
            Err(ExecutorError::Unavailable("cancel".into()))
        }

        async fn builders(
            &self,
            _workspace: WorkspaceId,
        ) -> Result<Vec<BuilderInfo>, ExecutorError> {
            Err(ExecutorError::Unavailable("builders".into()))
        }
    }

    /// The builders' slot, filled: a deploy of a Git kind builds.
    struct Builder;

    #[async_trait::async_trait]
    impl ever_one_deploy_api::pipeline::Builder for Builder {
        async fn start(
            &self,
            _order: ever_one_deploy_api::pipeline::BuildOrder,
        ) -> Result<String, ever_one_core::OneError> {
            Ok("b".into())
        }

        async fn state(
            &self,
            _id: &str,
        ) -> Result<ever_one_deploy_api::pipeline::BuildState, ever_one_core::OneError> {
            Err(ever_one_core::OneError::not_found("build"))
        }

        async fn cancel(&self, _id: &str) -> Result<(), ever_one_core::OneError> {
            Ok(())
        }
    }

    /// An executor that does not answer leaves it unknown whether a builder
    /// serves the workspace's other targets, never "none"; one that offers a builder node still
    /// says yes, and with every executor answering and none offering one, it is no.
    #[tokio::test]
    async fn an_executor_that_does_not_answer_leaves_it_unknown() {
        let builds = Builds::new();
        builds.install(Arc::new(Builder)).unwrap();
        let ws = WorkspaceId::new();
        let silent = BuildExecutors::new();
        silent.register(Arc::new(DoesNotAnswer));
        assert_eq!(
            builds_off_targets(&builds, &silent, ws).await,
            OffTargets::Unknown
        );
        silent.register(Arc::new(OffersANode));
        assert_eq!(
            builds_off_targets(&builds, &silent, ws).await,
            OffTargets::Yes
        );
        assert_eq!(
            builds_off_targets(&builds, &BuildExecutors::new(), ws).await,
            OffTargets::No
        );
    }

    /// An executor whose listing never ends: one reached over the network that stopped
    /// answering.
    struct Hangs;

    #[async_trait::async_trait]
    impl BuildExecutor for Hangs {
        fn kind(&self) -> &'static str {
            "hangs"
        }

        async fn start(
            &self,
            _job: BuildJob,
            _on: &Assignment,
            _key: &str,
        ) -> Result<BuildHandle, ExecutorError> {
            Err(ExecutorError::Unavailable("start".into()))
        }

        async fn events(
            &self,
            _build: &BuildHandle,
            _after: u64,
        ) -> Result<EventPage, ExecutorError> {
            Err(ExecutorError::Unavailable("events".into()))
        }

        async fn cancel(&self, _build: &BuildHandle) -> Result<(), ExecutorError> {
            Err(ExecutorError::Unavailable("cancel".into()))
        }

        async fn builders(
            &self,
            _workspace: WorkspaceId,
        ) -> Result<Vec<BuilderInfo>, ExecutorError> {
            std::future::pending().await
        }
    }

    /// An executor that hangs did not answer, once its time is up: whether a
    /// builder serves the workspace is not known, and the targets list and the detection are
    /// never held up by it. Another executor's builder node still says yes. On paused time, so
    /// the machine's load cannot decide it.
    #[tokio::test(start_paused = true)]
    async fn an_executor_that_hangs_did_not_answer() {
        let builds = Builds::new();
        builds.install(Arc::new(Builder)).unwrap();
        let ws = WorkspaceId::new();
        let hung = BuildExecutors::new();
        hung.register(Arc::new(Hangs));
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(10),
                builds_off_targets(&builds, &hung, ws)
            )
            .await,
            Ok(OffTargets::Unknown),
            "the answer waited on the executor that hangs"
        );
        hung.register(Arc::new(OffersANode));
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(10),
                builds_off_targets(&builds, &hung, ws)
            )
            .await,
            Ok(OffTargets::Yes),
            "a builder node beside an executor that hangs"
        );
    }

    /// A stack's blocker puts what it asks for in the document's
    /// `next_actions`, never `ready` beside it, once. The plan plans the stack, so the plan keeps
    /// it too. A warning adds nothing.
    #[test]
    fn a_stacks_blocker_says_what_is_next_in_the_detection_and_the_plan() {
        use ever_one_preflight_api::{Finding, Next};
        let blocker = Finding::blocker("detect", "stack.no_primary", "stack", "choose")
            .with_next(Next::PickPort);
        let warning = Finding::warning("detect", "stack.unsupported", "include", "not read");
        let mut doc = json!({ "next_actions": ["ready"] });
        super::stack_next_actions(&mut doc, &[], std::slice::from_ref(&warning), None);
        assert_eq!(doc, json!({ "next_actions": ["ready"] }));
        super::stack_next_actions(
            &mut doc,
            &[],
            &[blocker.clone(), warning, blocker.clone()],
            None,
        );
        assert_eq!(doc, json!({ "next_actions": ["pick_port"] }));
        assert_eq!(crate::actions::next_actions(&doc, &[]), ["pick_port"]);
        // What the detector asks already is listed once.
        let mut asked = json!({ "next_actions": ["pick_port"] });
        super::stack_next_actions(&mut asked, &[], &[blocker], None);
        assert_eq!(asked, json!({ "next_actions": ["pick_port"] }));
    }

    /// The plan routes to the primary's own port, so a stack with a primary has no port
    /// left to pick: the detector's `pick_port` goes (`ready` when nothing else is left), unless
    /// a finding that keeps the detection from `ready` asks for it. With no primary it stays.
    #[test]
    fn a_stack_with_a_primary_has_no_port_to_pick() {
        use ever_one_build_detect::{Finding as DetectorFinding, Next as DetectorNext};
        let next_of =
            |list: serde_json::Value, detector: &[DetectorFinding], primary: Option<&str>| {
                let mut doc = json!({ "next_actions": list });
                super::stack_next_actions(&mut doc, detector, &[], primary);
                doc["next_actions"].clone()
            };
        assert_eq!(
            next_of(json!(["pick_port"]), &[], Some("web")),
            json!(["ready"])
        );
        assert_eq!(
            next_of(json!(["set_variable", "pick_port"]), &[], Some("web")),
            json!(["set_variable"])
        );
        assert_eq!(
            next_of(json!(["pick_port"]), &[], None),
            json!(["pick_port"])
        );
        let asks = DetectorFinding::blocker("detect.no_port", "Dockerfile", "give the port")
            .with_next(DetectorNext::PickPort);
        assert_eq!(
            next_of(
                json!(["pick_port"]),
                std::slice::from_ref(&asks),
                Some("web")
            ),
            json!(["pick_port"]),
            "a blocker asks for it"
        );
        let says = DetectorFinding::warning("detect.no_port", "Dockerfile", "give the port")
            .with_next(DetectorNext::PickPort);
        assert_eq!(
            next_of(json!(["pick_port"]), &[says], Some("web")),
            json!(["ready"]),
            "a warning does not keep it"
        );
    }

    /// A stack's port step is its own code, `set_port_values`: the
    /// person gives `port_values` at detect or at a plan of the flow, where a plan's
    /// `set_variable` is a create's `values`. A port no service takes while an entry's variables
    /// gave none asks it, in words that name `port_values`; the detection's `next_actions` say it
    /// beside the blocker, never `set_variable`, and the plan keeps it.
    #[test]
    fn a_stacks_port_step_is_its_own_code() {
        let read = super::stack::of_text(
            "compose.yaml",
            "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:${WEB_TARGET}\"]\n",
            &super::stack::PortValues::default(),
            None,
            None,
            Some(8080),
        );
        let blocker = read
            .findings
            .iter()
            .find(|f| f.code == "stack.port_not_published")
            .unwrap();
        assert_eq!(
            blocker.next.map(super::Next::as_str),
            Some("set_port_values")
        );
        assert!(blocker.fix.contains("`port_values`"), "{}", blocker.fix);
        let unresolved = read
            .findings
            .iter()
            .find(|f| f.code == "stack.port_unresolved")
            .unwrap();
        assert_eq!(
            unresolved.next.map(super::Next::as_str),
            Some("set_port_values")
        );
        let mut doc = json!({ "next_actions": ["ready"] });
        super::stack_next_actions(&mut doc, &[], &read.findings, read.primary.as_deref());
        assert_eq!(doc, json!({ "next_actions": ["set_port_values"] }));
        assert_eq!(crate::actions::next_actions(&doc, &[]), ["set_port_values"]);
    }
}
