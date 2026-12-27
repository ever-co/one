//! `flow-steps-fake` — stand-in workflow kinds (spec 082 / H61): the second provider of the step,
//! trigger and hold seams (constitution I), for tests, demos and the end-to-end suite, until the
//! plugins that own each capability register their own kinds.
//!
//! Registers only with `{"enabled": true}` (or `ONE_FLOW_FAKE=1`); never in production by
//! accident. Then it adds:
//!
//! - **fallback step kinds** `deploy`, `rollback`, `backup`, `restore`, `restart` and
//!   `run_command` ([`fake`]): each records one effect per idempotency key, can be scripted to be
//!   slow or to fail, and records a cancel that reaches running work. A registration of the same
//!   kind by its owner (deployments, backups, …) replaces the fallback. When an adapter serves
//!   `fake` targets in the `WorkloadTargets` slot (`deploy-fake`'s in-memory target), `deploy`,
//!   `rollback` and `restart` also act at it, through the slot, and are done once it is seen
//!   holding what they did ([`target`]);
//! - the trigger kind `fake.event` (event type `fake.event`, topic `flows-fake:<workspace>`);
//! - a scripted hold provider;
//! - `POST /v1/flow-steps-fake/script` (make a kind slow or failing, hold or release a subject,
//!   emit a `fake.event`) and `GET /v1/flow-steps-fake/effects` (effects and cancels by key).
//!
//! The fake kinds need `flow-steps-fake:run` from whoever saves a workflow with them (admins and
//! owners by default), so the save-time permission rule is exercised as with a real kind.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod fake;
pub mod target;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_deploy_api::workload_target::{WorkloadTargets, conformance};
use ever_one_flow_api::trigger::Subject;
use ever_one_flow_api::{FlowSteps, FlowTriggers, Holds, Runner};
use ever_one_http_api::{ApiError, CurrentPrincipal, HttpSurface, PublicUrl, TopicRule};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};

pub use fake::{EVENT, Effect, Fake, shared};
pub use target::{target_id, workload_subject};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("flow-steps-fake"),
    name: "Stand-in workflow kinds",
    version: "0.1.0",
    description: "Fallback workflow steps, a fake event trigger and a scripted hold, for tests and demos (opt-in).",
    capabilities: &[Capability::PluginRoute],
    permissions: &[
        "flow-steps-fake:run",
        "flow-steps-fake:read",
        "flow-steps-fake:script",
    ],
    outbound_hosts: &[],
    env: &["ONE_FLOW_FAKE"],
    storage: &[],
};

/// The plugin's settings (key `flow-steps-fake`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    enabled: bool,
    /// Serve an installation whose public URL is not this machine (a demo). Off by default: the
    /// stand-in steps do nothing, so a production installation must never take them by mistake.
    #[serde(default)]
    allow_non_loopback: bool,
}

/// Whether the public URL names this machine, by the installation's own rule
/// (`PublicUrl::is_loopback`): `localhost` and `.localhost` names, `127/8` and `[::1]`. A user name
/// in front of the host (`http://127.0.0.1@one.example.com`) does not count.
fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

/// Why it does not start on an installation that is not this machine. It names the public URL
/// without a user name or password written in it.
fn refusal(public_url: &str) -> String {
    format!(
        "its deploy, rollback, backup, restore, restart and run_command steps record effects and \
         do nothing, so it serves loopback installations only (the public URL is {}); a demo \
         installation sets \"allow_non_loopback\": true",
        PublicUrl(public_url.to_owned()).shown()
    )
}

/// The warning it logs once on: what it stands in for, and on which public URL, without a user
/// name or password written in it.
fn stand_ins_warning(public_url: &str) -> String {
    format!(
        "flow-steps-fake is ON (the public URL is {}): the workflow steps deploy, rollback, \
         backup, restore, restart and run_command are STAND-INS that do nothing until their \
         owning plugins replace them; never enable it in production",
        PublicUrl(public_url.to_owned()).shown()
    )
}

/// Whether the stand-in kinds may serve an installation at `public_url`.
fn allowed(public_url: &str, allow_non_loopback: bool) -> bool {
    allow_non_loopback || is_loopback(public_url)
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// Registers the fake kinds and the hold provider over `fake` into the slots (what `init` does
/// when the plugin is enabled); `deploy`, `rollback` and `restart` act at the `fake` target of
/// `targets` when an adapter serves it.
pub fn register_into(
    fake: &Fake,
    steps: &FlowSteps,
    triggers: &FlowTriggers,
    holds: &Holds,
    targets: Option<WorkloadTargets>,
) {
    let at = target::AtTarget::new(targets, fake.ledger.clone());
    for spec in fake::KINDS {
        let _ = steps.register(
            *spec,
            Runner::Code(Arc::new(fake::FakeStep {
                kind: spec.id,
                fake: fake.clone(),
                at: at.clone(),
            })),
        );
    }
    let _ = triggers.register(fake::EVENT_KIND, Some(Arc::new(fake::FakeMatch)));
    let _ = holds.register(Arc::new(fake::FakeHold(fake.clone())));
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    fake: Fake,
}

/// The plugin.
#[derive(Default)]
pub struct FlowStepsFakePlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl FlowStepsFakePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FlowStepsFakePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "enabled": { "type": "boolean", "description": "Register the stand-in kinds (default false; also ONE_FLOW_FAKE=1). Loopback installations only." },
                "allow_non_loopback": { "type": "boolean", "description": "Also on an installation whose public URL is not this machine (a demo); default false." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let enabled = settings.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_FLOW_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            return Ok(());
        }
        let r = cx.resources();
        let public_url = r.get::<PublicUrl>().map(|u| u.0).unwrap_or_default();
        if !allowed(&public_url, settings.allow_non_loopback) {
            return Err(PluginError::config(MANIFEST.id, refusal(&public_url)));
        }
        let warning = stand_ins_warning(&public_url);
        tracing::warn!("{warning}");
        let fake = shared();
        register_into(
            &fake,
            &r.require::<FlowSteps>(MANIFEST.id)?,
            &r.require::<FlowTriggers>(MANIFEST.id)?,
            &r.require::<Holds>(MANIFEST.id)?,
            r.get::<WorkloadTargets>(),
        );
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            fake,
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

/// What `POST /v1/flow-steps-fake/script` takes; every part is optional.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptBody {
    /// A step kind to script: its next `fail` starts fail, and each start takes `slow` polls.
    kind: Option<String>,
    #[serde(default)]
    fail: u32,
    #[serde(default)]
    slow: u32,
    /// A text each start of `kind` logs (one log line per line of it) and its scripted failure
    /// quotes.
    say: Option<String>,
    /// How the process `kind`'s starts ask the workload target for behaves: `crash-loop` or
    /// `probe-fails` (the conformance image contract), `healthy` when absent.
    behavior: Option<String>,
    /// A subject to hold (until `until`, RFC 3339; absent: no known end).
    hold: Option<Subject>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    until: Option<time::OffsetDateTime>,
    /// A subject to release.
    release: Option<Subject>,
    /// A `fake.event` to emit with this data.
    event: Option<Value>,
}

async fn script(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "flow-steps-fake:script").await?;
    let body: ScriptBody =
        serde_json::from_value(body).map_err(|e| ApiError::invalid(e.to_string()))?;
    let ws = access.workspace;
    // Everything is checked before anything changes: a refused script
    // leaves the fake as it was.
    if let Some(kind) = &body.kind
        && !fake::KINDS.iter().any(|k| k.id == kind)
    {
        return Err(ApiError::invalid(format!("no fake step kind `{kind}`")));
    }
    if body.kind.is_none() && body.behavior.is_some() {
        return Err(ApiError::invalid("`behavior` goes with a `kind`"));
    }
    let behavior = body.behavior.filter(|b| b != conformance::HEALTHY);
    if let Some(b) = &behavior
        && ![conformance::CRASH_LOOP, conformance::PROBE_FAILS].contains(&b.as_str())
    {
        return Err(ApiError::invalid(format!(
            "`behavior` is `healthy`, `crash-loop` or `probe-fails`, not `{b}`"
        )));
    }
    if body.event.as_ref().is_some_and(|data| !data.is_object()) {
        return Err(ApiError::invalid("`event` is an object"));
    }
    if let Some(kind) = &body.kind {
        deps.fake
            .script_saying(ws, kind, body.fail, body.slow, body.say.clone());
        deps.fake.behave(ws, kind, behavior);
    }
    if let Some(subject) = body.hold {
        deps.fake.hold(ws, subject, body.until);
    }
    if let Some(subject) = &body.release {
        deps.fake.release(ws, subject);
    }
    let mut event_id = Value::Null;
    if let Some(data) = body.event {
        event_id = json!(emit(&deps.pool, ws, data).await?);
    }
    Ok(Json(json!({ "ok": true, "event": event_id })))
}

async fn emit(pool: &PgPool, workspace: WorkspaceId, data: Value) -> Result<String, OneError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| OneError::from(ever_one_db::DbError::sql(e)))?;
    let row = OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(format!("flows-fake:{workspace}"), EVENT, data),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit()
        .await
        .map_err(|e| OneError::from(ever_one_db::DbError::sql(e)))?;
    Ok(row.id.to_string())
}

#[derive(Debug, Deserialize)]
struct EffectsQuery {
    key: Option<String>,
}

async fn effects(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<EffectsQuery>,
) -> Result<Json<Value>, ApiError> {
    let access = Access::require(&deps.pool, &deps.tenancy, &p, "flow-steps-fake:read").await?;
    Ok(Json(json!({
        "effects": deps.fake.effects(access.workspace, q.key.as_deref()),
        "cancels": deps.fake.cancels(access.workspace),
    })))
}

impl HttpSurface for FlowStepsFakePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        // Not enabled: no route at all.
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/script", post(script))
            .route("/effects", get(effects))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_core::WorkspaceId;
    use ever_one_flow_api::testing::{EffectLog, TestEnv, conformance, sample_input};
    use ever_one_flow_api::trigger::SubjectKind;
    use ever_one_flow_api::{FlowSteps, FlowTriggers, Holds, StepEnv as _, StepKindSpec};
    use serde_json::json;

    use super::fake::{Fake, KINDS};

    /// The kit reads effects and cancels from the fake, per key.
    struct Log(Fake, WorkspaceId);

    impl EffectLog for Log {
        fn effects(&self, key: &str) -> usize {
            self.0.effects(self.1, Some(key)).len()
        }
        fn cancels(&self, key: &str) -> Option<usize> {
            Some(self.0.cancels(self.1).iter().filter(|k| *k == key).count())
        }
    }

    fn slots(fake: &Fake) -> (FlowSteps, FlowTriggers, Holds) {
        let (steps, triggers, holds) = (FlowSteps::new(), FlowTriggers::new(), Holds::new());
        super::register_into(fake, &steps, &triggers, &holds, None);
        (steps, triggers, holds)
    }

    fn sample(kind: &str) -> serde_json::Value {
        match kind {
            "deploy" => json!({ "commit": "abc1234" }),
            "rollback" => json!({ "data": true }),
            "backup" => json!({ "scope": "databases" }),
            "restore" => json!({ "backup": "bkp_1" }),
            "run_command" => json!({ "command": "true" }),
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn the_kind_conformance_kit_passes_on_every_fake_kind() {
        let fake = Fake::default();
        let (steps, _, _) = slots(&fake);
        let env = TestEnv::new();
        let log = Log(fake.clone(), env.workspace());
        assert_eq!(steps.ids().len(), KINDS.len());
        for (i, kind) in steps.all().iter().enumerate() {
            // Fast, then slow: both paths keep one effect per key and take a cancel.
            for slow in [0, 2] {
                fake.script(env.workspace(), kind.spec.id, 0, slow);
                let input = sample_input(sample(kind.spec.id), &format!("{i}-{slow}"));
                conformance(kind, &env, &input, &log)
                    .await
                    .unwrap_or_else(|broken| panic!("{}: {broken:?}", kind.spec.id));
            }
            // Its schema takes the sample input.
            ever_one_plugin_api::schema::validate(&(kind.spec.inputs)(), &sample(kind.spec.id))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_scripted_kind_fails_the_number_of_times_asked_then_works() {
        let fake = Fake::default();
        let (steps, _, _) = slots(&fake);
        let env = TestEnv::new();
        fake.script(env.workspace(), "deploy", 1, 0);
        let deploy = steps.get("deploy").unwrap();
        let first =
            ever_one_flow_api::testing::drive(&deploy, &env, &sample_input(json!({}), "f1"))
                .await
                .unwrap()
                .0;
        assert!(matches!(
            first,
            ever_one_flow_api::Polled::Failed {
                retryable: true,
                ..
            }
        ));
        let second =
            ever_one_flow_api::testing::drive(&deploy, &env, &sample_input(json!({}), "f2"))
                .await
                .unwrap()
                .0;
        assert!(matches!(second, ever_one_flow_api::Polled::Done(_)));
        // Another workspace's script does not reach this one.
        assert_eq!(fake.effects(WorkspaceId::new(), None).len(), 0);
    }

    #[tokio::test]
    async fn the_fake_kinds_are_fallbacks_the_owner_replaces() {
        let fake = Fake::default();
        let (steps, triggers, holds) = slots(&fake);
        assert!(
            steps
                .all()
                .iter()
                .all(|k| k.spec.fallback && k.spec.permission == "flow-steps-fake:run")
        );
        let real = StepKindSpec::new("deploy", "deployments", "Deploy");
        assert_eq!(
            steps.register(
                real,
                ever_one_flow_api::Runner::Code(Arc::new(
                    ever_one_flow_api::testing::ScriptedStep::new()
                ))
            ),
            ever_one_flow_api::Registered::Replaced
        );
        assert_eq!(
            triggers.event_types().into_iter().collect::<Vec<_>>(),
            vec!["fake.event"]
        );
        // The hold: held until the time asked, then not; another subject never.
        let ws = WorkspaceId::new();
        let app = ever_one_flow_api::trigger::Subject {
            kind: SubjectKind::Resource,
            id: "res_1".into(),
        };
        let at = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        assert!(holds.held(ws, &app, at).await.is_none());
        fake.hold(ws, app.clone(), Some(at + time::Duration::hours(1)));
        assert!(holds.held(ws, &app, at).await.is_some());
        assert!(
            holds
                .held(ws, &app, at + time::Duration::hours(2))
                .await
                .is_none()
        );
        assert!(holds.held(WorkspaceId::new(), &app, at).await.is_none());
        fake.release(ws, &app);
        assert!(holds.held(ws, &app, at).await.is_none());
    }

    #[test]
    fn it_serves_loopback_installations_unless_a_demo_asks() {
        assert!(super::allowed("http://localhost:8970", false));
        assert!(super::allowed("http://127.0.0.1:8970", false));
        assert!(super::allowed("http://[::1]:8970", false));
        assert!(super::allowed("http://one.localhost:8970", false));
        // A public installation refuses it, unless the operator says it is a demo.
        assert!(!super::allowed("https://app.example.com", false));
        assert!(!super::allowed("http://127.0.0.1@one.example.com", false));
        assert!(!super::allowed("http://admin@localhost:8970", false));
        assert!(!super::allowed(
            "http://localhost:80@evil.example.com",
            false
        ));
        assert!(!super::allowed("", false));
        assert!(super::allowed("https://demo.example.com", true));
        assert!(super::settings(&json!({ "enabled": true, "allow_non_loopback": true })).is_ok());
    }

    #[test]
    fn the_fake_event_matches_on_equal_fields() {
        use ever_one_flow_api::TriggerMatch as _;
        let event = ever_one_core::Event::new(
            ulid::Ulid::new(),
            1,
            format!("flows-fake:{}", WorkspaceId::new()),
            super::EVENT,
            time::OffsetDateTime::UNIX_EPOCH,
            json!({ "name": "down", "bucket": "b1", "subject": { "kind": "resource", "id": "res_1" } }),
        );
        let fired = super::fake::FakeMatch
            .matches(&json!({ "name": "down" }), &event)
            .unwrap();
        assert_eq!(fired.bucket, "b1");
        assert_eq!(fired.subject.unwrap().id, "res_1");
        assert!(
            super::fake::FakeMatch
                .matches(&json!({ "name": "up" }), &event)
                .is_none()
        );
        assert!(super::fake::FakeMatch.workspace(&event).is_some());
    }

    /// The refusal names the public URL without the user name or password
    /// written in it.
    #[test]
    fn its_refusal_never_shows_the_public_urls_user_name_or_password() {
        let text = super::refusal("http://admin:s3cret@localhost:8970");
        for secret in ["admin", "s3cret"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(text.contains("http://localhost:8970"), "{text}");
    }

    /// The warning it logs once on names the public URL without the user name or password
    /// written in it.
    #[test]
    fn its_warning_never_shows_the_public_urls_user_name_or_password() {
        let text = super::stand_ins_warning("http://admin:s3cret@localhost:8970");
        for secret in ["admin", "s3cret"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(text.contains("http://localhost:8970"), "{text}");
    }
}
