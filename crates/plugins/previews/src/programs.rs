//! The preview programs (spec 033 / H12, plan §3).
//!
//! `previews.reconcile` (one per group, subject the group):
//!
//! ```text
//! gate → plan → instances → deploy → wait → ready
//!   a failure at any step → failed (the group says why)
//! ```
//!
//! - **gate** ends a reconcile that a newer request or a destroy has replaced, and leaves
//!   the group `limited` when its project runs as many previews as it may ([`crate::caps`]).
//! - **plan** reads the project's settings, finds its template environment (decision 4) and the
//!   resources of it a preview copies: `app`, `static` and `stack`. Its databases become
//!   members with their modes ([`crate::databases`]); a `shared` one the preview may not have
//!   fails it by name. A seed becomes a release command of one app's instance
//!   ([`crate::seeds`]). An untrusted head whose template builds from source fails
//!   `untrusted-registry` when the builder says it would refuse the head's build.
//! - **instances** makes each one's per-ref instance through `Resources::create_instance`,
//!   disposable (decision 17).
//! - **deploy** asks H10's `DeployRequests` for one deployment per instance, of the named commit
//!   or image, else of the instance's head, keyed so a step run twice starts each once.
//! - **wait** reads each pipeline's program until all have ended; any that did not go live
//!   fails the preview with its reason (`seed-failed` when its seed failed).
//!
//! `previews.destroy`: each instance's workload removed (`DeployRequests::teardown`), then the
//! instance (`Resources::remove_instance`), then the group `destroyed`. Host reservations stay.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::pipeline::{
    DeployOptions, DeployOrder, DeploySource, DeployTrigger, TeardownOrder, builds_from_source,
};
use ever_one_programs::{
    Flow, OnConflict, Program, ProgramId, Spec, Status, StepCx, StepError, StepResult,
};
use ever_one_resources_api::slots::{CatalogScope, InstanceRequest, ResourceInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::{Deps, caps, databases, seeds, settings, store};

/// The kinds a preview copies by default; `zero-site` keeps spec 012's path (decision 8).
pub const COPIED_KINDS: [&str; 3] = ["app", "static", "stack"];

/// The pause between two looks at the pipelines.
pub const POLL: Duration = Duration::from_secs(5);

/// One template resource of a preview, as the programs follow it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberState {
    /// The template resource.
    pub template: String,
    /// Its instance, once made.
    #[serde(default)]
    pub instance: Option<String>,
    /// The instance's deployment pipeline (`prg_…`), once requested.
    #[serde(default)]
    pub program: Option<String>,
    /// The pipeline ended with the instance live.
    #[serde(default)]
    pub live: bool,
    /// What the instance's spec changes over the template's (a merge patch): a git source follows
    /// the preview's ref and never deploys by itself; the seed's app gets the seed's
    /// release command.
    #[serde(default)]
    pub overrides: Option<Value>,
}

/// The overrides of a template whose spec has a git source: the source's ref becomes the
/// preview's (a branch, a tag or a commit, or a pull request's head `branch`), and automatic
/// deploys are off, so only the preview deploys the instance.
#[must_use]
pub fn source_overrides(spec: &Value, ref_key: &str, branch: Option<&str>) -> Option<Value> {
    if spec.pointer("/source/kind").and_then(Value::as_str) != Some("git") {
        return None;
    }
    if let Some(b) = branch {
        return Some(json!({ "source": {
            "ref": { "branch": b, "tag": null, "commit": null }, "auto": "off" } }));
    }
    let source_ref = match ever_one_deploy_api::PreviewRef::from_key(ref_key)? {
        ever_one_deploy_api::PreviewRef::Branch(b) => {
            Some(json!({ "branch": b, "tag": null, "commit": null }))
        }
        ever_one_deploy_api::PreviewRef::Tag(t) => {
            Some(json!({ "tag": t, "branch": null, "commit": null }))
        }
        ever_one_deploy_api::PreviewRef::Commit(c) => {
            Some(json!({ "commit": c, "branch": null, "tag": null }))
        }
        ever_one_deploy_api::PreviewRef::Pull(_) => None,
    };
    Some(match source_ref {
        Some(r) => json!({ "source": { "ref": r, "auto": "off" } }),
        None => json!({ "source": { "auto": "off" } }),
    })
}

/// Why an untrusted head is not previewed: the builder would refuse its build (`why`, the
/// builder's words), on a push registry whose grants hand out a credential that opens what its
/// account can. Pushing elsewhere moves the workspace's trusted builds
/// too, so the reason says a separate workspace keeps them apart.
pub(crate) fn untrusted_registry(why: &str) -> String {
    format!(
        "untrusted-registry: {why} Moving this workspace's push registry moves its trusted \
         builds too; a separate workspace keeps them apart."
    )
}

/// `base` (a merge patch) with `key` set to `value`.
fn patched(base: Option<Value>, key: &str, value: Value) -> Value {
    let mut out = match base {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    out.insert(key.to_owned(), value);
    Value::Object(out)
}

/// The copied templates and their overrides: a git source's, and on the app the seed runs
/// on, the seed's release command (decision 18). `Err` says why the seed cannot run.
fn templates_of(
    copied: Vec<ResourceInfo>,
    settings: &settings::Settings,
    ref_key: &str,
    branch: Option<&str>,
) -> Result<Vec<(String, Option<Value>)>, String> {
    let seed = settings.seed.as_ref();
    let seeded = match seed {
        None => None,
        Some(seed) => {
            let apps: Vec<(&str, &Value)> = copied
                .iter()
                .filter(|r| r.kind == "app")
                .map(|r| (r.name.as_str(), &r.spec))
                .collect();
            Some((seed, seeds::target(seed, &apps)?.to_owned()))
        }
    };
    copied
        .into_iter()
        .map(|r| {
            let overrides = source_overrides(&r.spec, ref_key, branch);
            // Decision 21: an app's or a stack's processes are held to the size.
            let overrides = match caps::clamp(&r.spec, &settings.size) {
                Some(processes) if r.kind == "app" || r.kind == "stack" => {
                    Some(patched(overrides, "processes", processes))
                }
                _ => overrides,
            };
            let overrides = match &seeded {
                Some((seed, name)) if r.kind == "app" && *name == r.name => {
                    Some(seeds::overrides(&r.name, &r.spec, seed, overrides)?)
                }
                _ => overrides,
            };
            Ok((r.id, overrides))
        })
        .collect()
}

/// What `previews.reconcile` remembers between steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The group (`prv_…`).
    pub preview: String,
    /// The project.
    pub project_id: String,
    /// The ref.
    pub ref_key: String,
    /// This request (one per `previews.create`): its deployments are keyed by it, so asking
    /// again deploys again while a step run twice deploys once.
    #[serde(default)]
    pub request: String,
    /// The commit to deploy, when one was named.
    #[serde(default)]
    pub commit: Option<String>,
    /// The image to deploy, when one was named.
    #[serde(default)]
    pub image: Option<String>,
    /// The branch a git instance follows, when it is not the ref's own: a same-repository
    /// pull request's head.
    #[serde(default)]
    pub source_branch: Option<String>,
    /// When the instances expire.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// Who asked (`acc_…`), for the deployments' history.
    #[serde(default)]
    pub actor: Option<String>,
    /// The template resources and what became of them.
    #[serde(default)]
    pub members: Vec<MemberState>,
    /// Why it failed.
    #[serde(default)]
    pub failure: Option<String>,
    /// The group's head is untrusted (decision 11): its instances are marked so, and get no
    /// secrets, no deploy hook and only isolated builders. Read from the group in `plan`.
    #[serde(default)]
    pub untrusted: bool,
}

/// `previews.reconcile`.
#[derive(Clone)]
pub struct Reconcile(pub(crate) Deps);

impl std::fmt::Debug for Reconcile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reconcile").finish_non_exhaustive()
    }
}

/// Ends a program as failed, keeping the reason for the group.
#[allow(
    clippy::unnecessary_wraps,
    reason = "returned where a step's result is expected"
)]
fn fail(failure: &mut Option<String>, why: impl Into<String>) -> StepResult {
    let why = why.into();
    *failure = Some(why.clone());
    Ok(Flow::fail(why))
}

/// The environment a project's previews copy (decision 4): the settings' own, else `staging`,
/// else `development`, else `production`.
async fn template_environment(
    deps: &Deps,
    workspace: WorkspaceId,
    project_id: &str,
    named: Option<&str>,
) -> Result<Option<ever_one_resources_api::slots::EnvironmentInfo>, StepError> {
    let candidates: Vec<&str> = named.map_or_else(
        || vec!["staging", "development", "production"],
        |name| vec![name],
    );
    for name in candidates {
        if let Some(env) = deps
            .catalog
            .environment_named(workspace, project_id, name)
            .await?
        {
            return Ok(Some(env));
        }
    }
    Ok(None)
}

/// How a pipeline that ended went: `Ok(())` when the instance is live (or had nothing new),
/// else why not.
fn outcome(status: Status, outcome: Option<&Value>, error: Option<&str>) -> Result<(), String> {
    let outcome = outcome.unwrap_or(&Value::Null);
    if status == Status::Succeeded
        && (outcome.get("release").is_some() || outcome["skipped"] == true)
    {
        return Ok(());
    }
    for (key, why) in [
        ("rolled_back", "its deployment was rolled back"),
        ("canceled", "its deployment was canceled"),
        ("rejected", "its deployment was rejected"),
        ("superseded", "its deployment was superseded"),
    ] {
        if outcome[key] == true {
            // A rollback says why (a failing `every_deploy` seed among others).
            return Err(outcome["reason"]
                .as_str()
                .map_or_else(|| why.to_owned(), |reason| format!("{why}: {reason}")));
        }
    }
    Err(error.map_or_else(
        || "its deployment did not go live".to_owned(),
        |e| format!("its deployment failed: {e}"),
    ))
}

impl Reconcile {
    /// A queued reconcile that a newer request (or a destroy) replaced ends here, before it
    /// deploys a head that is no longer the group's. Decision 21: a group beyond its
    /// project's `max_active` is `limited`, and nothing is made.
    async fn gate(&self, cx: &StepCx<'_>, state: &ReconcileState) -> StepResult {
        let deps = &self.0;
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        if !store::is_current(&mut tx, &state.preview, cx.id().as_str()).await? {
            return Flow::done(&json!({ "preview": state.preview, "superseded": true }));
        }
        let settings = settings::of_project(&mut tx, state.workspace, &state.project_id).await?;
        let admission = caps::admit(
            &mut tx,
            &state.project_id,
            &state.preview,
            settings.max_active,
        )
        .await?;
        if let caps::Admission::Limited { running } = admission {
            crate::feedback::arm(deps, &mut tx, &state.preview).await?;
            tx.commit().await.map_err(store::pg)?;
            return Flow::done(
                &json!({ "preview": state.preview, "status": "limited", "running": running }),
            );
        }
        tx.commit().await.map_err(store::pg)?;
        Ok(Flow::next("plan"))
    }

    async fn plan(&self, state: &mut ReconcileState) -> StepResult {
        let deps = &self.0;
        let (settings, group) = {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            (
                settings::of_project(&mut conn, state.workspace, &state.project_id).await?,
                store::get(&mut conn, state.workspace, &state.preview).await?,
            )
        };
        // Decision 11: an untrusted head's instances are marked untrusted, so its
        // builds and releases get no secret, it builds only on isolated builders, and no deploy
        // hook deploys it. A group that is gone is treated as untrusted.
        state.untrusted = group.is_none_or(|g| g.trust != "trusted");
        let Some(env) = template_environment(
            deps,
            state.workspace,
            &state.project_id,
            settings.template.as_deref(),
        )
        .await?
        else {
            return fail(
                &mut state.failure,
                "the project has no template environment (staging, development or production)",
            );
        };
        let (template_dbs, copied): (Vec<_>, Vec<_>) = deps
            .catalog
            .resources(state.workspace, CatalogScope::Environment(env.id.clone()))
            .await?
            .into_iter()
            .filter(|r| r.kind == databases::KIND || COPIED_KINDS.contains(&r.kind.as_str()))
            .partition(|r| r.kind == databases::KIND);
        let modes = match databases::modes(
            deps,
            state.workspace,
            &settings,
            &env,
            &template_dbs,
            state.untrusted,
        )
        .await?
        {
            Ok(modes) => modes,
            Err(why) => return fail(&mut state.failure, why),
        };
        if copied.is_empty() {
            return fail(
                &mut state.failure,
                format!(
                    "the template environment `{}` has no app, static site or stack to copy",
                    env.name
                ),
            );
        }
        // Builds refuse an untrusted build on a push registry whose grants do not narrow the
        // credential: an untrusted head that builds from source fails here, by name, before any
        // instance is made. A named image builds nothing. The builder
        // answers, so an installation that builds locally refuses nothing; without a builder, the
        // deployment fails at its build step.
        if state.untrusted
            && state.image.is_none()
            && copied.iter().any(|r| builds_from_source(&r.spec))
            && let Ok(builder) = deps.builds.builder()
            && let Some(why) = builder.untrusted_refusal(state.workspace).await?
        {
            return fail(&mut state.failure, untrusted_registry(&why));
        }
        let templates = match templates_of(
            copied,
            &settings,
            &state.ref_key,
            state.source_branch.as_deref(),
        ) {
            Ok(templates) => templates,
            Err(why) => return fail(&mut state.failure, why),
        };
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let modes: Vec<(String, &str)> = modes
            .into_iter()
            .map(|(id, mode)| (id, mode.as_str()))
            .collect();
        store::set_databases(&mut conn, &state.preview, &modes).await?;
        for (template, _) in &templates {
            store::set_member(&mut conn, &state.preview, template, None, None).await?;
        }
        state.members = templates
            .into_iter()
            .map(|(template, overrides)| MemberState {
                template,
                instance: None,
                program: None,
                live: false,
                overrides,
            })
            .collect();
        Ok(Flow::next("instances"))
    }

    async fn instances(&self, state: &mut ReconcileState) -> StepResult {
        let deps = &self.0;
        for i in 0..state.members.len() {
            if state.members[i].instance.is_some() {
                continue;
            }
            let template = state.members[i].template.clone();
            let mut request = InstanceRequest::new(
                state.workspace,
                ever_one_core::Principal::System,
                &template,
                &state.ref_key,
            )
            .expiring(state.expires_at)
            // Decision 17: preview data is disposable, never exported before a destroy.
            .disposable();
            if let Some(overrides) = state.members[i].overrides.clone() {
                request = request.with_overrides(overrides);
            }
            if state.untrusted {
                request = request.untrusted();
            }
            let id = match deps.resources.create_instance(request).await {
                Ok(id) => id,
                Err(e) if e.is_retryable() => return Err(StepError::transient(e)),
                Err(e) => {
                    return fail(
                        &mut state.failure,
                        format!("an instance of {template}: {e}"),
                    );
                }
            };
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            store::set_member(&mut conn, &state.preview, &template, Some(&id), None).await?;
            state.members[i].instance = Some(id);
        }
        Ok(Flow::next("deploy"))
    }

    async fn deploy(&self, state: &mut ReconcileState) -> StepResult {
        let deps = &self.0;
        let actor = state.actor.as_deref().and_then(|a| a.parse().ok());
        for i in 0..state.members.len() {
            let member = &state.members[i];
            let (Some(instance), None) = (member.instance.clone(), &member.program) else {
                continue;
            };
            // A commit is a git source's: an image-spec instance deploys its image. Only a
            // git source has overrides of its source (a seed's are of its deploy block).
            let git = member
                .overrides
                .as_ref()
                .is_some_and(|o| o.get("source").is_some());
            let source = match (&state.image, &state.commit, git) {
                (Some(image), _, _) => DeploySource::Image {
                    reference: image.clone(),
                },
                (None, Some(sha), true) => DeploySource::Commit { sha: sha.clone() },
                _ => DeploySource::Head,
            };
            let order = DeployOrder {
                workspace: state.workspace,
                resource: instance.clone(),
                trigger: DeployTrigger::Preview,
                trigger_detail: json!({ "preview": state.preview, "ref": state.ref_key }),
                source,
                actor,
                options: DeployOptions {
                    preview_ref: Some(state.ref_key.clone()),
                    ..DeployOptions::default()
                },
                key: Some(format!("{}:{}:{instance}", state.preview, state.request)),
            };
            let requested = match deps.deploys.request(order).await {
                Ok(r) => r,
                Err(e) if e.is_retryable() => return Err(StepError::transient(e)),
                Err(e) => {
                    return fail(
                        &mut state.failure,
                        format!("a deployment of {instance}: {e}"),
                    );
                }
            };
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            store::set_member(
                &mut conn,
                &state.preview,
                &state.members[i].template,
                None,
                Some(&requested.program),
            )
            .await?;
            state.members[i].program = Some(requested.program);
        }
        Ok(Flow::next("wait"))
    }

    async fn wait(&self, cx: &StepCx<'_>, state: &mut ReconcileState) -> StepResult {
        let deps = &self.0;
        let Some(starter) = &deps.starter else {
            return Err(StepError::permanent("this build runs no programs"));
        };
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let mut waiting = false;
        for i in 0..state.members.len() {
            let member = &state.members[i];
            if member.live {
                continue;
            }
            let Some(program) = member.program.as_deref() else {
                continue;
            };
            let id = ProgramId::parse(program)
                .map_err(|_| StepError::permanent("a pipeline id that does not read"))?;
            let Some(view) = starter.get(&mut conn, &id).await? else {
                return fail(&mut state.failure, "a deployment's pipeline is gone");
            };
            if !view.status.is_final() {
                waiting = true;
                continue;
            }
            match outcome(
                view.status,
                view.outcome.as_ref(),
                view.last_error.as_deref(),
            ) {
                Ok(()) => state.members[i].live = true,
                Err(why) => {
                    let instance = member.instance.clone().unwrap_or_default();
                    let why = seeds::failure(&instance, &why)
                        .unwrap_or_else(|| format!("{instance}: {why}"));
                    return fail(&mut state.failure, why);
                }
            }
        }
        if waiting {
            return Ok(Flow::sleep(cx.now(), POLL));
        }
        Ok(Flow::next("ready"))
    }
}

#[async_trait]
impl Program for Reconcile {
    const KIND: &'static str = "previews.reconcile";
    type State = ReconcileState;

    fn spec(&self) -> Spec {
        Spec {
            start: "gate",
            group: Some("preview"),
            on_conflict: OnConflict::Queue,
            on_fail: Some("failed"),
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut ReconcileState) -> StepResult {
        match cx.label() {
            "gate" => self.gate(cx, state).await,
            "plan" => self.plan(state).await,
            "instances" => self.instances(state).await,
            "deploy" => self.deploy(state).await,
            "wait" => self.wait(cx, state).await,
            "ready" => {
                let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
                store::settle(&mut conn, &state.preview, "ready", None).await?;
                crate::feedback::arm(&self.0, &mut conn, &state.preview).await?;
                Flow::done(&json!({ "preview": state.preview, "status": "ready" }))
            }
            "failed" => {
                let why = state
                    .failure
                    .clone()
                    .unwrap_or_else(|| "the preview did not finish".to_owned());
                let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
                store::settle(&mut conn, &state.preview, "failed", Some(&why)).await?;
                crate::feedback::arm(&self.0, &mut conn, &state.preview).await?;
                Flow::done(&json!({ "preview": state.preview, "status": "failed" }))
            }
            other => Err(StepError::permanent(format!(
                "previews.reconcile has no step `{other}`"
            ))),
        }
    }
}

/// What `previews.destroy` remembers between steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestroyState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The group.
    pub preview: String,
    /// The instances and their teardown programs.
    #[serde(default)]
    pub instances: Vec<(String, Option<String>)>,
    /// The group's project, read in `begin`: the slot it frees goes to the project's oldest
    /// `limited` group.
    #[serde(default)]
    pub project_id: String,
    /// The nightly sweep's: `instances` are a destroyed group's that were left behind; they
    /// are torn down and removed, and the group is left as it is.
    #[serde(default)]
    pub sweep: bool,
}

/// `previews.destroy`.
#[derive(Clone)]
pub struct Destroy(pub(crate) Deps);

impl std::fmt::Debug for Destroy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destroy").finish_non_exhaustive()
    }
}

impl Destroy {
    async fn begin(&self, state: &mut DestroyState) -> StepResult {
        if state.sweep {
            return Ok(Flow::next("teardown"));
        }
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        // A second destroy, queued behind one that finished, finds nothing left to do.
        let Some(group) = store::get(&mut conn, state.workspace, &state.preview)
            .await?
            .filter(|g| g.status != "destroyed")
        else {
            return Ok(Flow::next("done"));
        };
        store::set_status(&mut conn, &state.preview, "destroying", None).await?;
        crate::feedback::arm(&self.0, &mut conn, &state.preview).await?;
        state.project_id.clone_from(&group.project_id);
        state.instances = group
            .members
            .into_iter()
            .filter_map(|m| m.instance)
            .map(|i| (i, None))
            .collect();
        Ok(Flow::next("teardown"))
    }

    async fn teardown(&self, cx: &StepCx<'_>, state: &mut DestroyState) -> StepResult {
        let deps = &self.0;
        let Some(starter) = &deps.starter else {
            return Err(StepError::permanent("this build runs no programs"));
        };
        for i in 0..state.instances.len() {
            if state.instances[i].1.is_some() {
                continue;
            }
            let program = deps
                .deploys
                .teardown(TeardownOrder {
                    workspace: state.workspace,
                    resource: state.instances[i].0.clone(),
                })
                .await?;
            state.instances[i].1 = Some(program);
        }
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        for (instance, program) in &state.instances {
            let Some(program) = program else { continue };
            let id = ProgramId::parse(program)
                .map_err(|_| StepError::permanent("a teardown id that does not read"))?;
            match starter.get(&mut conn, &id).await? {
                Some(view) if !view.status.is_final() => {
                    return Ok(Flow::sleep(cx.now(), POLL));
                }
                Some(view) if view.status != Status::Succeeded => {
                    return Err(StepError::NeedsHuman(format!(
                        "the workload of {instance} was not removed: {}",
                        view.last_error.unwrap_or_default()
                    )));
                }
                _ => {}
            }
        }
        Ok(Flow::next("remove"))
    }

    async fn remove(&self, state: &DestroyState) -> StepResult {
        for (instance, _) in &state.instances {
            self.0.resources.remove_instance(instance).await?;
        }
        if state.sweep {
            return Flow::done(
                &json!({ "preview": state.preview, "swept": state.instances.len() }),
            );
        }
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        store::set_status(&mut conn, &state.preview, "destroyed", None).await?;
        crate::feedback::arm(&self.0, &mut conn, &state.preview).await?;
        drop(conn);
        // Decision 21: the slot goes to the project's oldest `limited` group. A failure
        // here does not undo the destroy; that group starts at its next update instead.
        if !state.project_id.is_empty()
            && let Err(error) = caps::admit_next(&self.0, &state.project_id).await
        {
            tracing::warn!(preview = %state.preview, %error, "previews: starting a limited preview");
        }
        Flow::done(&json!({ "preview": state.preview, "status": "destroyed" }))
    }
}

#[async_trait]
impl Program for Destroy {
    const KIND: &'static str = "previews.destroy";
    type State = DestroyState;

    fn spec(&self) -> Spec {
        Spec {
            start: "begin",
            group: Some("preview"),
            on_conflict: OnConflict::Queue,
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut DestroyState) -> StepResult {
        match cx.label() {
            "begin" => self.begin(state).await,
            "teardown" => self.teardown(cx, state).await,
            "remove" => self.remove(state).await,
            "done" => Flow::done(&json!({ "preview": state.preview })),
            other => Err(StepError::permanent(format!(
                "previews.destroy has no step `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_programs::Status;
    use serde_json::json;

    use super::{outcome, source_overrides};

    #[test]
    fn a_git_template_follows_the_previews_ref_and_never_deploys_itself() {
        let git = json!({ "source": { "kind": "git", "repo": "acme/shop",
                                      "ref": { "branch": "main" } } });
        assert_eq!(
            source_overrides(&git, "branch:feature/x", None),
            Some(
                json!({ "source": { "ref": { "branch": "feature/x", "tag": null,
                                              "commit": null }, "auto": "off" } })
            )
        );
        assert_eq!(
            source_overrides(&git, "pr:42", None),
            Some(json!({ "source": { "auto": "off" } }))
        );
        assert_eq!(
            source_overrides(&json!({ "image": "x" }), "branch:x", None),
            None
        );
        // A same-repository pull request follows its head branch.
        assert_eq!(
            source_overrides(&git, "pr:42", Some("feature/y")),
            Some(
                json!({ "source": { "ref": { "branch": "feature/y", "tag": null,
                                              "commit": null }, "auto": "off" } })
            )
        );
    }

    #[test]
    fn a_pipeline_counts_as_live_only_with_its_release() {
        assert_eq!(
            outcome(
                Status::Succeeded,
                Some(&json!({ "release": "rel_1" })),
                None
            ),
            Ok(())
        );
        assert_eq!(
            outcome(Status::Succeeded, Some(&json!({ "skipped": true })), None),
            Ok(())
        );
        assert!(
            outcome(
                Status::Succeeded,
                Some(&json!({ "rolled_back": true })),
                None
            )
            .unwrap_err()
            .contains("rolled back")
        );
        assert!(
            outcome(Status::Failed, None, Some("build-failed: x"))
                .unwrap_err()
                .contains("build-failed")
        );
        assert!(outcome(Status::Succeeded, Some(&json!({ "canceled": true })), None).is_err());
        // An `every_deploy` seed that fails on a later deployment rolls it back: the reason
        // carries the command's failure, which the group reads as `seed-failed`.
        let why = outcome(
            Status::Succeeded,
            Some(&json!({ "rolled_back": true,
                          "reason": "release_command_failed: preview-seed (exit 1)\nboom" })),
            None,
        )
        .unwrap_err();
        assert_eq!(
            crate::seeds::failure("res_1", &why).as_deref(),
            Some("seed-failed: the seed on res_1 failed (exit 1)\nboom")
        );
    }
}
