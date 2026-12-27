//! `preflight-fake` — scripted pre-flight findings and failure explanations (spec 083 / H62): the
//! fake provider of the `preflight` contract (constitution I: every contract has a fake), so the
//! deploy flow's tests drive every finding and explanation without a real host or target.
//!
//! - `POST /v1/preflight-fake/findings {check, workspace?, findings, delay_ms?, fail?}` scripts
//!   what the check `check` answers: for one workspace, or for every workspace without one. The
//!   scripted check takes the id's place in the `PreflightChecks` slot (replacing a real check of
//!   that id in this app, which is what a test scripting `target.ready` wants); it answers
//!   after `delay_ms` (to drive the slot's time budget), or fails with `fail`.
//! - `POST /v1/preflight-fake/explanations {phase?, exit_code?, message_contains?, cause, fix,
//!   next}` adds an explanation the explainer `preflight-fake` answers for the failures it matches
//!   (the first scripted match wins).
//!
//! Registers only with `{"enabled": true}` (or `ONE_PREFLIGHT_FAKE=1`); never in production.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_preflight_api::{
    Explainer, Explainers, Explanation, FailureFacts, Finding, NextStep, PreflightCheck,
    PreflightChecks, PreflightInput,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("preflight-fake"),
    name: "Fake pre-flight checks (tests)",
    version: "0.1.0",
    description: "Scripted pre-flight findings and failure explanations, for tests (opt-in).",
    capabilities: &[Capability::PluginRoute],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_PREFLIGHT_FAKE"],
    storage: &[],
};

/// The id of the explainer this plugin registers.
pub const EXPLAINER: &str = "preflight-fake";

/// The most findings one script holds.
const FINDINGS_MAX: usize = 50;
/// The longest a scripted check may wait before it answers.
const DELAY_MAX_MS: u64 = 30_000;

/// What a scripted check answers.
#[derive(Debug, Clone, Default)]
struct Script {
    findings: Vec<Finding>,
    delay: Duration,
    fail: bool,
}

/// An explanation and the failures it matches.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scripted {
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    message_contains: Option<String>,
    cause: String,
    fix: String,
    next: NextStep,
}

impl Scripted {
    fn matches(&self, facts: &FailureFacts) -> bool {
        self.phase.as_ref().is_none_or(|p| *p == facts.phase)
            && self.exit_code.is_none_or(|c| Some(c) == facts.exit_code)
            && self.message_contains.as_ref().is_none_or(|t| {
                facts.message.contains(t.as_str())
                    || facts.last_lines.iter().any(|l| l.contains(t.as_str()))
            })
    }
}

#[derive(Debug, Default)]
struct Book {
    /// `(check, workspace)` → its script; `None` serves every workspace.
    checks: BTreeMap<(String, Option<WorkspaceId>), Script>,
    explanations: Vec<Scripted>,
}

/// The fake: the script book and the slots it registers into.
#[derive(Clone)]
pub struct Fake {
    book: Arc<Mutex<Book>>,
    checks: PreflightChecks,
}

impl Fake {
    /// A fake registering its checks into `checks` and its explainer into `explainers`.
    #[must_use]
    pub fn new(checks: PreflightChecks, explainers: &Explainers) -> Self {
        let fake = Self {
            book: Arc::new(Mutex::new(Book::default())),
            checks,
        };
        explainers.register(Arc::new(BookExplainer(fake.book.clone())));
        fake
    }

    fn with<T>(&self, f: impl FnOnce(&mut Book) -> T) -> T {
        f(&mut self.book.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Scripts what the check `check` answers for `workspace` (`None`: every workspace): these
    /// findings after `delay`, or a failure. Registers the check the first time.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a malformed check id, too many findings or too long a delay.
    pub fn script_check(
        &self,
        check: &str,
        workspace: Option<WorkspaceId>,
        findings: Vec<Finding>,
        delay: Duration,
        fail: bool,
    ) -> Result<(), OneError> {
        let valid = !check.is_empty()
            && check.len() <= 64
            && check
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
        if !valid {
            return Err(OneError::invalid(
                "`check` is 1 to 64 characters of a-z, 0-9, `.`, `_` and `-`",
            ));
        }
        if findings.len() > FINDINGS_MAX {
            return Err(OneError::invalid(format!(
                "at most {FINDINGS_MAX} findings a check"
            )));
        }
        if delay > Duration::from_millis(DELAY_MAX_MS) {
            return Err(OneError::invalid(format!(
                "`delay_ms` is at most {DELAY_MAX_MS}"
            )));
        }
        self.with(|b| {
            b.checks.insert(
                (check.to_owned(), workspace),
                Script {
                    findings,
                    delay,
                    fail,
                },
            );
        });
        self.checks.register(Arc::new(BookCheck {
            id: check.to_owned(),
            book: self.book.clone(),
        }));
        Ok(())
    }

    /// Adds an explanation answered for the failures it matches.
    fn script_explanation(&self, scripted: Scripted) {
        self.with(|b| b.explanations.push(scripted));
    }
}

/// A check whose answers are scripted.
struct BookCheck {
    id: String,
    book: Arc<Mutex<Book>>,
}

impl BookCheck {
    fn script(&self, workspace: WorkspaceId) -> Option<Script> {
        let book = self.book.lock().unwrap_or_else(PoisonError::into_inner);
        book.checks
            .get(&(self.id.clone(), Some(workspace)))
            .or_else(|| book.checks.get(&(self.id.clone(), None)))
            .cloned()
    }
}

#[async_trait]
impl PreflightCheck for BookCheck {
    fn id(&self) -> &str {
        &self.id
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        self.script(input.workspace).is_some()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        let Some(script) = self.script(input.workspace) else {
            return Ok(Vec::new());
        };
        if !script.delay.is_zero() {
            tokio::time::sleep(script.delay).await;
        }
        if script.fail {
            return Err(OneError::Upstream {
                service: self.id.clone(),
                message: "scripted failure".into(),
            });
        }
        Ok(script.findings)
    }
}

/// The explainer answering scripted explanations.
struct BookExplainer(Arc<Mutex<Book>>);

#[async_trait]
impl Explainer for BookExplainer {
    fn id(&self) -> &'static str {
        EXPLAINER
    }

    async fn explain(&self, facts: &FailureFacts) -> Option<Explanation> {
        let book = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        book.explanations
            .iter()
            .find(|s| s.matches(facts))
            .map(|s| Explanation {
                cause: s.cause.clone(),
                fix: s.fix.clone(),
                next: s.next,
                explainer: String::new(),
            })
    }
}

/// The plugin's settings (key `preflight-fake`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    enabled: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The plugin.
#[derive(Default)]
pub struct FakePreflightPlugin {
    fake: OnceLock<Option<Fake>>,
}

impl FakePreflightPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FakePreflightPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = settings(cx.config())?.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_PREFLIGHT_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            let _ = self.fake.set(None);
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(
            cx.resources(),
            MANIFEST.id,
            "ONE_PREFLIGHT_FAKE",
        )?;
        let r = cx.resources();
        let fake = Fake::new(
            r.require::<PreflightChecks>(MANIFEST.id)?,
            &r.require::<Explainers>(MANIFEST.id)?,
        );
        let _ = self.fake.set(Some(fake));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for FakePreflightPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(fake)) = self.fake.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/findings", post(findings))
            .route("/explanations", post(explanations))
            .with_state(fake)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingsBody {
    check: String,
    /// The workspace the script serves; absent for every workspace.
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    findings: Vec<Finding>,
    #[serde(default)]
    delay_ms: u64,
    #[serde(default)]
    fail: bool,
}

/// Scripts what a check answers.
async fn findings(
    State(fake): State<Fake>,
    Json(body): Json<FindingsBody>,
) -> ApiResult<Json<Value>> {
    let workspace = body
        .workspace
        .as_deref()
        .map(str::parse::<WorkspaceId>)
        .transpose()
        .map_err(|_| ApiError::invalid("`workspace` is a workspace id"))?;
    let count = body.findings.len();
    fake.script_check(
        &body.check,
        workspace,
        body.findings,
        Duration::from_millis(body.delay_ms),
        body.fail,
    )
    .map_err(ApiError::from)?;
    Ok(Json(json!({ "check": body.check, "findings": count })))
}

/// Adds a scripted explanation.
async fn explanations(
    State(fake): State<Fake>,
    Json(body): Json<Scripted>,
) -> ApiResult<Json<Value>> {
    if body.cause.trim().is_empty() || body.fix.trim().is_empty() {
        return Err(ApiError::invalid("`cause` and `fix` are required"));
    }
    fake.script_explanation(body);
    let count = fake.with(|b| b.explanations.len());
    Ok(Json(json!({ "explanations": count })))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ever_one_core::{Principal, WorkspaceId};
    use ever_one_preflight_api::{
        CHECK_UNAVAILABLE, Explainers, FailureFacts, Finding, Next, NextStep, PreflightChecks,
        PreflightInput,
    };
    use serde_json::json;

    use super::{Fake, Scripted};

    fn input(ws: WorkspaceId) -> PreflightInput {
        PreflightInput::new(ws, Principal::Anonymous)
    }

    /// The fake is a provider of the contract — scripted findings reach the slot's run, for
    /// the workspace they were scripted for only (another workspace is the control).
    #[tokio::test]
    async fn scripted_findings_reach_the_slot_for_their_workspace() {
        let checks = PreflightChecks::new();
        let explainers = Explainers::new();
        let fake = Fake::new(checks.clone(), &explainers);
        let ws = WorkspaceId::new();
        let other = WorkspaceId::new();
        assert!(checks.run(&input(ws)).await.is_empty(), "nothing scripted");
        let private = Finding::blocker("", "source.private", "acme/site", "connect the host")
            .with_next(Next::ConnectGit);
        fake.script_check(
            "source.access",
            Some(ws),
            vec![private],
            Duration::ZERO,
            false,
        )
        .unwrap();
        let found = checks.run(&input(ws)).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, "source.private");
        assert_eq!(found[0].check, "source.access");
        assert_eq!(found[0].next, Some(Next::ConnectGit));
        assert!(
            checks.run(&input(other)).await.is_empty(),
            "another workspace"
        );
        // A script for every workspace reaches the other one too; the specific one still wins.
        fake.script_check(
            "source.access",
            None,
            vec![Finding::warning("", "source.rate_limited", "fake", "wait")],
            Duration::ZERO,
            false,
        )
        .unwrap();
        assert_eq!(
            checks.run(&input(other)).await[0].code,
            "source.rate_limited"
        );
        assert_eq!(checks.run(&input(ws)).await[0].code, "source.private");
        assert_eq!(checks.ids(), ["source.access"], "registered once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_or_failing_script_is_unavailable() {
        let checks =
            PreflightChecks::with_timeouts(Duration::from_millis(100), Duration::from_secs(1));
        let fake = Fake::new(checks.clone(), &Explainers::new());
        let ws = WorkspaceId::new();
        fake.script_check(
            "target.ready",
            Some(ws),
            Vec::new(),
            Duration::from_secs(2),
            false,
        )
        .unwrap();
        fake.script_check("names.free", Some(ws), Vec::new(), Duration::ZERO, true)
            .unwrap();
        let found = checks.run(&input(ws)).await;
        let codes: Vec<(&str, &str)> = found
            .iter()
            .map(|f| (f.check.as_str(), f.code.as_str()))
            .collect();
        assert_eq!(
            codes,
            [
                ("target.ready", CHECK_UNAVAILABLE),
                ("names.free", CHECK_UNAVAILABLE)
            ]
        );
        assert!(
            fake.script_check("Bad Id", None, Vec::new(), Duration::ZERO, false)
                .is_err()
        );
        assert!(
            fake.script_check("x", None, Vec::new(), Duration::from_secs(31), false)
                .is_err()
        );
    }

    #[tokio::test]
    async fn scripted_explanations_answer_the_failures_they_match() {
        let explainers = Explainers::new();
        let fake = Fake::new(PreflightChecks::new(), &explainers);
        let oom = FailureFacts {
            phase: "start".into(),
            exit_code: Some(137),
            ..FailureFacts::default()
        };
        assert!(explainers.explain(&oom).await.is_none(), "nothing scripted");
        let scripted: Scripted = serde_json::from_value(json!({
            "exit_code": 137, "cause": "out of memory", "fix": "give it more",
            "next": "increase_memory"
        }))
        .unwrap();
        fake.script_explanation(scripted);
        let found = explainers.explain(&oom).await.unwrap();
        assert_eq!(found.next, NextStep::IncreaseMemory);
        assert_eq!(found.explainer, super::EXPLAINER);
        // Control: a failure it does not match.
        let exit_one = FailureFacts {
            exit_code: Some(1),
            ..oom
        };
        assert!(explainers.explain(&exit_one).await.is_none());
    }
}
