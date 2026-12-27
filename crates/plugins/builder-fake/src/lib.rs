//! `builder-fake` — the scripted build executor (spec 032 / H11 decision 6): the fake provider of
//! the executor seam (constitution I), for tests, demos and the end-to-end suite.
//!
//! Registers only with `{"enabled": true}` (or `ONE_BUILDER_FAKE=1`); never in production by
//! accident. Its kind is `fake`. A build runs in memory, on the clock:
//!
//! - it logs its checkout (never a credential) and its steps, then pushes one image per output
//!   (one per platform and an index when there are several) with digests derived from the build,
//!   and ends `succeeded`;
//! - the build argument `EVER_FAKE_BUILD_MS` makes it take that long (cancel tests); a duration
//!   past the job's timeout ends it `timed_out`; `EVER_FAKE_FAIL=1` makes its build step fail;
//! - each image carries the summary of a small SPDX SBOM when the job asks for one
//!   (`EVER_FAKE_NO_SBOM=1` leaves it out);
//! - `EVER_FAKE_LOG_LINES=<n>` prints `n` lines; `EVER_FAKE_LOG_PAGE=<n>` answers at most `n`
//!   events a page, as a builder streaming its output does (the build ends on the last);
//! - with the `testing` feature only (the end-to-end suite's; never a build of the server):
//!   `EVER_FAKE_LEAK=1` prints its clone credential and build secrets (a leaking build, for the
//!   redaction tests), and with `EVER_FAKE_FAIL=1` its failure's message quotes the clone
//!   credential too; `EVER_FAKE_START_LOST=1` takes a build but answers its first start
//!   `unavailable`, as a builder whose answer was lost, so the start runs again under the same
//!   key and gets the build it took;
//!   `EVER_FAKE_IMAGE_LEAK=1` puts its first build secret in the image, which fails the build
//!   `secret_leak` before any push, naming the secret;
//! - it keeps a record of every build it started and every cache it exported, so tests can say
//!   "no builder ran" (reuse, A-H11-8) and "an untrusted build exported nothing" (A-H11-10);
//! - a test sets the builders it offers a workspace, or makes it not answer for one, as an executor
//!   that cannot be reached.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_build_api::{
    Assignment, BuildEvent, BuildExecutor, BuildExecutors, BuildHandle, BuildJob, BuilderInfo,
    BuilderTier, BuiltImage, EventPage, ExecutorError, FailureReason, LogStream, Outcome,
    PruneReport, PruneScope, Sequenced, StepStatus,
};
use ever_one_core::WorkspaceId;
use ever_one_image_registry_api::{Digest, Platform};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::time::Instant;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("builder-fake"),
    name: "Scripted builder",
    version: "0.1.0",
    description: "Builds that run in memory with scripted durations and failures, for tests and demos (opt-in).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_BUILDER_FAKE"],
    storage: &[],
};

/// The executor kind.
pub const KIND: &str = "fake";
/// The build argument that sets how long a build takes, in milliseconds.
pub const DURATION_ARG: &str = "EVER_FAKE_BUILD_MS";
/// The build argument that makes the build step fail (`1`).
pub const FAIL_ARG: &str = "EVER_FAKE_FAIL";
/// The build argument that makes the build print that many log lines (log tests).
pub const LOG_LINES_ARG: &str = "EVER_FAKE_LOG_LINES";
/// The build argument that makes the build print its clone credential and build secrets (`1`):
/// a leaking build, for the redaction tests. With the `testing` feature only.
pub const LEAK_ARG: &str = "EVER_FAKE_LEAK";
/// The build argument that makes the first start of a build take it and answer `unavailable`
/// (`1`), as a builder whose answer was lost: the start runs again under the same key and gets
/// the build it took, which runs the first job. With the `testing` feature only.
pub const START_LOST_ARG: &str = "EVER_FAKE_START_LOST";
/// The build argument that makes the first start of a build answer `busy` without taking it
/// (`1`): the start runs again, maybe on another server, with a job composed anew, which the
/// builder then runs. With the `testing` feature only.
pub const START_BUSY_ARG: &str = "EVER_FAKE_START_BUSY";

/// Whether `job` turns on the test-only switch `arg` (`1`). With the `testing` feature only,
/// which the server turns on as a dev-dependency.
#[cfg(feature = "testing")]
fn testing(job: &BuildJob, arg: &str) -> bool {
    job.args.get(arg).is_some_and(|v| v == "1")
}

/// Without the `testing` feature no test-only switch is ever on: a stub, so the off state is how
/// the fake is built, not a value a change could flip.
#[cfg(not(feature = "testing"))]
const fn testing(_job: &BuildJob, _arg: &str) -> bool {
    false
}

/// The clone credential a leaking build (`EVER_FAKE_LEAK=1`) quotes in what it says.
fn leaked_credential(job: &BuildJob) -> Option<&str> {
    match &job.checkout {
        ever_one_build_api::Checkout::Git {
            auth: ever_one_build_api::GitAuth::Header { value, .. },
            ..
        } if testing(job, LEAK_ARG) => Some(value.expose()),
        _ => None,
    }
}
/// The build argument that pages the events (`n` at most a page).
pub const LOG_PAGE_ARG: &str = "EVER_FAKE_LOG_PAGE";
/// The build argument that makes the build attach no SBOM though the job asks for one (`1`).
pub const NO_SBOM_ARG: &str = "EVER_FAKE_NO_SBOM";
/// The build argument that makes the image hold the job's first build secret (`1`): the check
/// before the push finds it and the build fails `secret_leak`, as a node's builder does.
pub const IMAGE_LEAK_ARG: &str = "EVER_FAKE_IMAGE_LEAK";

/// The secret a `EVER_FAKE_IMAGE_LEAK=1` build's image holds: its first.
fn leak_of(job: &BuildJob) -> Option<String> {
    job.args
        .get(IMAGE_LEAK_ARG)
        .is_some_and(|v| v == "1")
        .then(|| job.secrets.keys().next().cloned())
        .flatten()
}

/// The SBOM a fake build attaches (SPDX JSON): three packages, two licences and one unknown.
#[must_use]
pub fn fake_sbom() -> serde_json::Value {
    serde_json::json!({
        "spdxVersion": "SPDX-2.3",
        "packages": [
            { "name": "musl", "licenseConcluded": "MIT" },
            { "name": "busybox", "licenseConcluded": "GPL-2.0-only" },
            { "name": "app", "licenseConcluded": "NOASSERTION" },
        ],
    })
}

#[derive(Debug)]
struct Build {
    job: BuildJob,
    assignment: Assignment,
    started: Instant,
    duration: Duration,
    fail: bool,
    /// The secret the image holds (`EVER_FAKE_IMAGE_LEAK`).
    leak: Option<String>,
    canceled: bool,
    events: Vec<Sequenced>,
}

impl Build {
    /// Scripts what it prints when it starts: its checkout, its build step's start, the lines
    /// asked for (`EVER_FAKE_LOG_LINES`) and a leaking build's values (`EVER_FAKE_LEAK`).
    fn script(&mut self) {
        let source = match &self.job.checkout {
            ever_one_build_api::Checkout::Git { url, commit, .. } => format!("{url} at {commit}"),
            ever_one_build_api::Checkout::Upload { sha256, .. } => format!("an upload ({sha256})"),
        };
        self.push(BuildEvent::Step {
            id: "1".into(),
            name: "checkout".into(),
            status: StepStatus::Started,
            duration_ms: None,
        });
        self.push(BuildEvent::Log {
            stream: LogStream::Stdout,
            line: format!("checking out {source}"),
        });
        self.push(BuildEvent::Step {
            id: "1".into(),
            name: "checkout".into(),
            status: StepStatus::Done,
            duration_ms: Some(0),
        });
        self.push(BuildEvent::Step {
            id: "2".into(),
            name: "build".into(),
            status: StepStatus::Started,
            duration_ms: None,
        });
        let lines = self
            .job
            .args
            .get(LOG_LINES_ARG)
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        for n in 1..=lines {
            self.push(BuildEvent::Log {
                stream: LogStream::Stdout,
                line: format!("step output line {n}"),
            });
        }
        if testing(&self.job, LEAK_ARG) {
            let mut leaked = Vec::new();
            if let ever_one_build_api::Checkout::Git {
                auth: ever_one_build_api::GitAuth::Header { value, .. },
                ..
            } = &self.job.checkout
            {
                leaked.push(value.expose().to_owned());
            }
            leaked.extend(self.job.secrets.values().map(|v| v.expose().to_owned()));
            for value in leaked {
                self.push(BuildEvent::Log {
                    stream: LogStream::Stdout,
                    line: format!("debug: the build printed {value} by mistake"),
                });
            }
        }
    }

    fn push(&mut self, event: BuildEvent) {
        let seq = self.events.last().map_or(0, |e| e.seq) + 1;
        self.events.push(Sequenced { seq, event });
    }

    fn finished(&self) -> Option<&Outcome> {
        match self.events.last() {
            Some(Sequenced {
                event: BuildEvent::Finished { outcome },
                ..
            }) => Some(outcome),
            _ => None,
        }
    }

    /// Moves the build along the clock (or to its cancel).
    fn advance(&mut self) {
        if self.finished().is_some() {
            return;
        }
        let elapsed = self.started.elapsed();
        let timeout = Duration::from_secs(u64::from(self.job.limits.timeout_secs));
        if self.canceled {
            self.push(BuildEvent::Log {
                stream: LogStream::Stderr,
                line: "canceled".into(),
            });
            self.push(BuildEvent::Finished {
                outcome: Outcome::Canceled,
            });
        } else if elapsed >= timeout && self.duration > timeout {
            self.push(BuildEvent::Finished {
                outcome: Outcome::TimedOut,
            });
        } else if elapsed >= self.duration {
            self.complete();
        }
    }

    /// The message of its scripted failure; a leaking build's (`EVER_FAKE_LEAK=1`) quotes its
    /// clone credential.
    fn failure(&self) -> String {
        let said = "the build step failed (scripted)";
        leaked_credential(&self.job).map_or_else(
            || said.to_owned(),
            |value| format!("{said}: it printed {value} by mistake"),
        )
    }

    fn complete(&mut self) {
        let took = u64::try_from(self.duration.as_millis()).unwrap_or(u64::MAX);
        if self.fail {
            self.push(BuildEvent::Log {
                stream: LogStream::Stderr,
                line: "error: the build step failed (scripted)".into(),
            });
            self.push(BuildEvent::Step {
                id: "2".into(),
                name: "build".into(),
                status: StepStatus::Failed,
                duration_ms: Some(took),
            });
            let message = self.failure();
            self.push(BuildEvent::Finished {
                outcome: Outcome::Failed {
                    reason: FailureReason::Build,
                    message,
                },
            });
            return;
        }
        self.push(BuildEvent::Step {
            id: "2".into(),
            name: "build".into(),
            status: StepStatus::Done,
            duration_ms: Some(took),
        });
        if let Some(name) = self.leak.clone() {
            self.push(BuildEvent::Log {
                stream: LogStream::Stdout,
                line: "checking the image for the build's secrets".into(),
            });
            self.push(BuildEvent::Finished {
                outcome: Outcome::Failed {
                    reason: FailureReason::SecretLeak,
                    message: format!(
                        "the build secret `{name}` is in the image (layer 1, /app/.env): mount it in the steps that use it, never copy or echo it into a file or a variable of the image"
                    ),
                },
            });
            return;
        }
        let mut images = Vec::new();
        let outputs = self.job.outputs.clone();
        for output in &outputs {
            let mut platforms = self.job.platforms.clone();
            platforms.sort();
            if platforms.len() > 1 {
                for platform in &platforms {
                    let digest = digest_of(
                        &self.job.build_id,
                        &output.repository,
                        &platform.to_string(),
                    );
                    self.push(BuildEvent::Pushed {
                        repository: output.repository.clone(),
                        digest,
                        platform: Some(platform.clone()),
                    });
                }
            }
            let names: Vec<String> = platforms.iter().map(ToString::to_string).collect();
            let digest = digest_of(&self.job.build_id, &output.repository, &names.join(","));
            self.push(BuildEvent::Log {
                stream: LogStream::Progress,
                line: format!("pushed {}@{digest}", output.repository),
            });
            self.push(BuildEvent::Pushed {
                repository: output.repository.clone(),
                digest: digest.clone(),
                platform: None,
            });
            let sbom = (self.job.attest.sbom
                && self.job.args.get(NO_SBOM_ARG).is_none_or(|v| v != "1"))
            .then(|| ever_one_build_api::SbomSummary::of_spdx(&fake_sbom()))
            .flatten();
            images.push(BuiltImage {
                repository: output.repository.clone(),
                digest,
                platforms,
                tags: output.tags.clone(),
                sbom,
            });
        }
        if let Some(export) = &self.job.cache.export {
            self.push(BuildEvent::Log {
                stream: LogStream::Progress,
                line: format!("exported cache to {export}"),
            });
        }
        self.push(BuildEvent::Finished {
            outcome: Outcome::Succeeded { images },
        });
    }
}

fn digest_of(build: &str, repository: &str, what: &str) -> Digest {
    Digest::sha256_of(format!("builder-fake|{build}|{repository}|{what}").as_bytes())
}

#[derive(Debug, Default)]
struct State {
    by_key: BTreeMap<String, String>,
    /// The keys whose first start was answered `busy` (`EVER_FAKE_START_BUSY`).
    refused: BTreeSet<String>,
    builds: BTreeMap<String, Build>,
    started: Vec<String>,
    exports: Vec<String>,
    builders: BTreeMap<WorkspaceId, Vec<BuilderInfo>>,
    unanswered: BTreeSet<WorkspaceId>,
}

/// The fake executor; clones share their builds.
#[derive(Debug, Clone, Default)]
pub struct FakeExecutor {
    state: Arc<Mutex<State>>,
}

/// The executor the plugin registers (one per process, so tests reach the same builds).
#[must_use]
pub fn shared() -> FakeExecutor {
    static FAKE: OnceLock<FakeExecutor> = OnceLock::new();
    FAKE.get_or_init(FakeExecutor::default).clone()
}

impl FakeExecutor {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the builders it offers `workspace` (an empty list: a workspace without builders).
    pub fn set_builders(&self, workspace: WorkspaceId, builders: Vec<BuilderInfo>) {
        self.lock().builders.insert(workspace, builders);
    }

    /// Whether it answers `workspace` (`false`: its builders are not listed, as an executor that
    /// cannot be reached; `true`, the default: they are again).
    pub fn set_answers(&self, workspace: WorkspaceId, answers: bool) {
        let mut state = self.lock();
        if answers {
            state.unanswered.remove(&workspace);
        } else {
            state.unanswered.insert(workspace);
        }
    }

    /// The build ids it started, in order.
    #[must_use]
    pub fn started(&self) -> Vec<String> {
        self.lock().started.clone()
    }

    /// The cache references it exported to, in order.
    #[must_use]
    pub fn exports(&self) -> Vec<String> {
        self.lock().exports.clone()
    }

    /// Where the scheduler placed a build (its builder, slot, and whether it runs on the
    /// resource's own target).
    #[must_use]
    pub fn assignment(&self, build_id: &str) -> Option<Assignment> {
        self.lock()
            .builds
            .get(build_id)
            .map(|b| b.assignment.clone())
    }

    /// The job a build ran with (secrets included: a test checks what reached the builder).
    #[must_use]
    pub fn job(&self, build_id: &str) -> Option<BuildJob> {
        self.lock().builds.get(build_id).map(|b| b.job.clone())
    }
}

#[async_trait]
impl BuildExecutor for FakeExecutor {
    fn kind(&self) -> &str {
        KIND
    }

    async fn builders(&self, workspace: WorkspaceId) -> Result<Vec<BuilderInfo>, ExecutorError> {
        let state = self.lock();
        if state.unanswered.contains(&workspace) {
            return Err(ExecutorError::Unavailable(
                "the fake builder does not answer this workspace".into(),
            ));
        }
        Ok(state
            .builders
            .get(&workspace)
            .cloned()
            .unwrap_or_else(|| vec![default_builder()]))
    }

    async fn start(
        &self,
        job: BuildJob,
        on: &Assignment,
        key: &str,
    ) -> Result<BuildHandle, ExecutorError> {
        let handle = |id: &str| BuildHandle {
            executor: KIND.into(),
            id: id.to_owned(),
            builder: on.builder.clone(),
        };
        let mut state = self.lock();
        if let Some(id) = state.by_key.get(key) {
            return Ok(handle(id));
        }
        job.validate()?;
        if testing(&job, START_BUSY_ARG) && state.refused.insert(key.to_owned()) {
            return Err(ExecutorError::Busy(
                "the fake builder refused the first start of this build".into(),
            ));
        }
        if state.builds.contains_key(&job.build_id) {
            return Err(ExecutorError::Invalid(format!(
                "build {} was started under another key",
                job.build_id
            )));
        }
        let duration = job
            .args
            .get(DURATION_ARG)
            .and_then(|ms| ms.parse::<u64>().ok())
            .map_or(Duration::ZERO, Duration::from_millis);
        let fail = job.args.get(FAIL_ARG).is_some_and(|v| v == "1");
        let leak = leak_of(&job);
        let id = job.build_id.clone();
        let mut build = Build {
            job,
            assignment: on.clone(),
            started: Instant::now(),
            duration,
            fail,
            leak,
            canceled: false,
            events: Vec::new(),
        };
        build.script();
        if let Some(export) = build.job.cache.export.clone() {
            state.exports.push(export);
        }
        // A leaking build's lost answer quotes its credential, as a builder's error may quote
        // what its job holds.
        let lost = testing(&build.job, START_LOST_ARG).then(|| {
            let said = "the fake builder took the build, but its answer was lost";
            leaked_credential(&build.job).map_or_else(
                || said.to_owned(),
                |value| format!("{said} (it printed {value} by mistake)"),
            )
        });
        state.started.push(id.clone());
        state.by_key.insert(key.to_owned(), id.clone());
        state.builds.insert(id.clone(), build);
        if let Some(said) = lost {
            return Err(ExecutorError::Unavailable(said));
        }
        Ok(handle(&id))
    }

    async fn events(&self, build: &BuildHandle, after: u64) -> Result<EventPage, ExecutorError> {
        let mut state = self.lock();
        let b = state
            .builds
            .get_mut(&build.id)
            .ok_or_else(|| ExecutorError::NotFound(format!("build {}", build.id)))?;
        b.advance();
        let page = b
            .job
            .args
            .get(LOG_PAGE_ARG)
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(usize::MAX);
        let mut events: Vec<Sequenced> =
            b.events.iter().filter(|e| e.seq > after).cloned().collect();
        let more = events.len() > page;
        events.truncate(page);
        let next = events.last().map_or(after, |e| e.seq);
        Ok(EventPage {
            events,
            next,
            finished: if more { None } else { b.finished().cloned() },
        })
    }

    async fn cancel(&self, build: &BuildHandle) -> Result<(), ExecutorError> {
        let mut state = self.lock();
        let b = state
            .builds
            .get_mut(&build.id)
            .ok_or_else(|| ExecutorError::NotFound(format!("build {}", build.id)))?;
        if b.finished().is_none() {
            b.canceled = true;
            b.advance();
        }
        Ok(())
    }

    async fn prune_cache(&self, scope: &PruneScope) -> Result<PruneReport, ExecutorError> {
        let _ = scope;
        Ok(PruneReport { freed_bytes: 0 })
    }
}

/// The plugin's settings (`ONE_PLUGIN_CONFIG`, key `builder-fake`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    enabled: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// The plugin: registers [`shared`] into the [`BuildExecutors`] slot when enabled.
#[derive(Debug, Default)]
pub struct BuilderFakePlugin;

impl BuilderFakePlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for BuilderFakePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = settings(cx.config())?.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_BUILDER_FAKE")
                .is_ok_and(|v| v == "1");
        if enabled {
            // Loopback installations only.
            ever_one_http_api::PublicUrl::loopback_only(
                cx.resources(),
                MANIFEST.id,
                "ONE_BUILDER_FAKE",
            )?;
            cx.resources()
                .require::<BuildExecutors>(MANIFEST.id)?
                .register(Arc::new(shared()));
        }
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

/// The builder it offers a workspace no test scripted: one builder node for both
/// architectures, with sixteen slots (one id for every workspace, so parallel tests share it).
#[must_use]
pub fn default_builder() -> BuilderInfo {
    BuilderInfo {
        id: "fake-builder".into(),
        executor: KIND.into(),
        tier: BuilderTier::Node,
        arch: vec!["amd64".into(), "arm64".into()],
        slots: 16,
        // The fake builds nothing for real; it may take untrusted builds (spec 033 / H12).
        isolated: true,
    }
}

/// A platform list for scripts: `linux/amd64`.
#[must_use]
pub fn amd64() -> Vec<Platform> {
    vec![Platform::linux("amd64")]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_build_api::conformance::{JobKind, ScriptedBuilder};
    use ever_one_build_api::{
        Assignment, Attest, BuildExecutor, BuildJob, CacheSpec, Checkout, ImageOutput, Limits,
        SecretsMode, Strategy, Trust,
    };
    use ever_one_core::WorkspaceId;
    use ever_one_image_registry_api::{GrantSecret, Platform, RegistryGrant, RepoScope};
    use time::OffsetDateTime;

    use super::{DURATION_ARG, FAIL_ARG, FakeExecutor, LEAK_ARG, START_BUSY_ARG, START_LOST_ARG};
    #[cfg(feature = "testing")]
    use ever_one_build_api::ExecutorError;
    #[cfg(not(feature = "testing"))]
    use ever_one_build_api::{GitAuth, Sensitive};

    fn job(kind: JobKind, n: u64) -> BuildJob {
        let mut args = BTreeMap::new();
        match kind {
            JobKind::Quick => {}
            JobKind::Slow => {
                args.insert(DURATION_ARG.to_owned(), "20000".to_owned());
            }
            JobKind::Failing => {
                args.insert(FAIL_ARG.to_owned(), "1".to_owned());
            }
        }
        BuildJob {
            build_id: format!("bld_{n:026}"),
            workspace: WorkspaceId::new(),
            strategy: Strategy::Dockerfile,
            checkout: Checkout::Git {
                url: "https://git.example.com/acme/shop.git".into(),
                commit: "0123456789abcdef0123456789abcdef01234567".into(),
                depth: Some(1),
                submodules: false,
                lfs: false,
                auth: ever_one_build_api::GitAuth::None,
            },
            root_dir: ".".into(),
            context: ".".into(),
            dockerfile: Some("Dockerfile".into()),
            dockerfile_inline: None,
            detect: None,
            buildpacks: None,
            target: None,
            args,
            secrets: BTreeMap::new(),
            secrets_mode: SecretsMode::Mount,
            platforms: vec![Platform::linux("amd64"), Platform::linux("arm64")],
            cache: CacheSpec::default(),
            outputs: vec![ImageOutput {
                repository: "conformance/web".into(),
                tags: vec![format!("bld-{n}")],
                grant: RegistryGrant {
                    registry: "registry.fake".into(),
                    username: "builder".into(),
                    secret: GrantSecret::Token("t".into()),
                    scopes: vec![RepoScope::push("conformance/web")],
                    expires_at: OffsetDateTime::now_utc() + time::Duration::minutes(5),
                },
            }],
            local: None,
            attest: Attest::default(),
            limits: Limits::default(),
            trust: Trust::Trusted,
            no_cache: false,
            debug: false,
            registry_cas: std::collections::BTreeMap::new(),
        }
    }

    /// The fake as a conformance host (each host its own executor: scenarios run in parallel).
    struct Host {
        executor: Arc<dyn BuildExecutor>,
    }

    fn next() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(1);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[async_trait]
    impl ScriptedBuilder for Host {
        fn executor(&self) -> Arc<dyn BuildExecutor> {
            self.executor.clone()
        }
        fn assignment(&self) -> Assignment {
            Assignment::default()
        }
        async fn job(&self, kind: JobKind) -> Result<BuildJob, String> {
            Ok(job(kind, next()))
        }
        fn patience(&self) -> Duration {
            Duration::from_mins(1)
        }
    }

    ever_one_build_api::build_executor_conformance!(async {
        Some(Host {
            executor: Arc::new(FakeExecutor::default()),
        })
    });

    #[tokio::test]
    async fn the_record_tells_what_ran_and_what_exported() {
        let fake = FakeExecutor::default();
        let mut trusted = job(JobKind::Quick, next());
        trusted.outputs[0]
            .grant
            .scopes
            .push(RepoScope::push("conformance/web/cache"));
        trusted.cache.export = Some("registry.fake/conformance/web/cache:ref-main".into());
        let mut untrusted = job(JobKind::Quick, next());
        untrusted.outputs[0]
            .grant
            .scopes
            .push(RepoScope::pull("conformance/web/cache"));
        untrusted.trust = Trust::Untrusted;
        untrusted.cache.import = vec!["registry.fake/conformance/web/cache:ref-main".into()];
        fake.start(trusted.clone(), &Assignment::default(), "a")
            .await
            .unwrap();
        fake.start(untrusted.clone(), &Assignment::default(), "b")
            .await
            .unwrap();
        assert_eq!(
            fake.started(),
            vec![trusted.build_id.clone(), untrusted.build_id.clone()]
        );
        assert_eq!(
            fake.exports(),
            vec!["registry.fake/conformance/web/cache:ref-main".to_owned()],
            "only the trusted build exported"
        );
    }

    /// Without the `testing` feature (every build of the server), a
    /// leaking build's switch prints nothing its job holds, and its first start is answered: a
    /// build argument alone never makes the fake print a credential a real host leased. Control:
    /// the build runs and fails as scripted.
    #[cfg(not(feature = "testing"))]
    #[tokio::test]
    async fn the_leak_switches_need_the_testing_feature() {
        let fake = FakeExecutor::default();
        let mut leaky = job(JobKind::Failing, next());
        if let Checkout::Git { auth, .. } = &mut leaky.checkout {
            *auth = GitAuth::Header {
                name: "Authorization".into(),
                value: Sensitive::new("Bearer leased-credential-5r8t"),
            };
        }
        leaky.args.insert(LEAK_ARG.to_owned(), "1".to_owned());
        leaky.args.insert(START_LOST_ARG.to_owned(), "1".to_owned());
        let started = fake.start(leaky, &Assignment::default(), "n3").await;
        let said = match &started {
            Ok(h) => {
                let (events, outcome) =
                    ever_one_build_api::conformance::run_to_end(&fake, h, Duration::from_mins(1))
                        .await
                        .unwrap();
                format!("{events:?} {outcome:?}")
            }
            Err(e) => e.to_string(),
        };
        assert_eq!(
            (started.is_ok(), said.contains("leased-credential-5r8t")),
            (true, false),
            "(its first start answered, what it said holding the credential): {said}"
        );
        assert!(
            said.contains("the build step failed (scripted)"),
            "control: {said}"
        );
    }

    /// Without the `testing` feature no test-only switch is on, a
    /// build asking for each notwithstanding (the switch check is a stub there). The workspace's
    /// tests build the fake with the feature on, so this runs in the fake's own tests
    /// (`cargo test -p ever-one-plugin-builder-fake`).
    #[cfg(not(feature = "testing"))]
    #[test]
    fn no_switch_is_on_without_the_testing_feature() {
        let mut asking = job(JobKind::Quick, next());
        for arg in [LEAK_ARG, START_LOST_ARG, START_BUSY_ARG] {
            asking.args.insert(arg.to_owned(), "1".to_owned());
        }
        for arg in [LEAK_ARG, START_LOST_ARG, START_BUSY_ARG] {
            assert!(!super::testing(&asking, arg), "{arg}");
        }
    }

    /// With the `testing` feature, each test-only switch
    /// is on when its build argument asks for it (`1`), and only then. Control: a build that does
    /// not ask for a switch never gets it.
    #[cfg(feature = "testing")]
    #[test]
    fn each_switch_is_on_only_when_asked() {
        let mut asking = job(JobKind::Quick, next());
        for arg in [LEAK_ARG, START_LOST_ARG, START_BUSY_ARG] {
            asking.args.insert(arg.to_owned(), "1".to_owned());
        }
        let plain = job(JobKind::Quick, next());
        for arg in [LEAK_ARG, START_LOST_ARG, START_BUSY_ARG] {
            assert_eq!(
                (super::testing(&asking, arg), super::testing(&plain, arg)),
                (true, false),
                "(asked, not asked): {arg}"
            );
        }
    }

    /// The busy switch: the first start of a build is
    /// answered `busy` and takes nothing; the next start under the same key takes the job it is
    /// given. With the `testing` feature only (the server's tests).
    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn a_busy_first_start_takes_nothing_and_the_next_takes_its_job() {
        let fake = FakeExecutor::default();
        let mut busy = job(JobKind::Quick, next());
        busy.args.insert(START_BUSY_ARG.to_owned(), "1".to_owned());
        let id = busy.build_id.clone();
        let first = fake
            .start(busy.clone(), &Assignment::default(), "busy")
            .await;
        assert!(
            matches!(first, Err(ExecutorError::Busy(_))) && fake.job(&id).is_none(),
            "the first start is refused and takes nothing: {first:?}"
        );
        let second = fake.start(busy, &Assignment::default(), "busy").await;
        assert!(
            second.is_ok() && fake.job(&id).is_some(),
            "control: the next start takes it: {second:?}"
        );
    }

    #[tokio::test]
    async fn a_build_past_its_timeout_times_out() {
        let fake = FakeExecutor::default();
        let mut slow = job(JobKind::Slow, next());
        slow.limits.timeout_secs = 1;
        let h = fake.start(slow, &Assignment::default(), "t").await.unwrap();
        let (_, outcome) =
            ever_one_build_api::conformance::run_to_end(&fake, &h, Duration::from_mins(1))
                .await
                .unwrap();
        assert_eq!(outcome, ever_one_build_api::Outcome::TimedOut);
    }

    /// Known-good controls: an executor that cancels every build, or starts a new one for a key
    /// it has seen, fails the scenario that looks for it.
    mod controls {
        use std::sync::Arc;

        use async_trait::async_trait;
        use ever_one_build_api::conformance::{cancel_stops_only_that_build, start_is_idempotent};
        use ever_one_build_api::{
            Assignment, BuildExecutor, BuildHandle, BuildJob, EventPage, ExecutorError,
        };

        use super::{FakeExecutor, Host};

        struct Broken {
            fake: FakeExecutor,
            cancel_all: bool,
            forget_keys: bool,
            handles: std::sync::Mutex<Vec<BuildHandle>>,
        }

        #[async_trait]
        impl BuildExecutor for Broken {
            fn kind(&self) -> &'static str {
                "fake"
            }
            async fn start(
                &self,
                mut job: BuildJob,
                on: &Assignment,
                key: &str,
            ) -> Result<BuildHandle, ExecutorError> {
                let key = if self.forget_keys {
                    job.build_id = format!("bld_{}", super::next() + 1_000_000);
                    format!("{key}-{}", job.build_id)
                } else {
                    key.to_owned()
                };
                let h = self.fake.start(job, on, &key).await?;
                self.handles.lock().unwrap().push(h.clone());
                Ok(h)
            }
            async fn events(
                &self,
                build: &BuildHandle,
                after: u64,
            ) -> Result<EventPage, ExecutorError> {
                self.fake.events(build, after).await
            }
            async fn cancel(&self, build: &BuildHandle) -> Result<(), ExecutorError> {
                if self.cancel_all {
                    let all = self.handles.lock().unwrap().clone();
                    for h in all {
                        self.fake.cancel(&h).await?;
                    }
                    Ok(())
                } else {
                    self.fake.cancel(build).await
                }
            }
        }

        fn host(cancel_all: bool, forget_keys: bool) -> Host {
            Host {
                executor: Arc::new(Broken {
                    fake: FakeExecutor::default(),
                    cancel_all,
                    forget_keys,
                    handles: std::sync::Mutex::default(),
                }),
            }
        }

        #[tokio::test]
        async fn cancelling_everything_fails_the_cancel_scenario() {
            assert!(
                cancel_stops_only_that_build(&host(true, false))
                    .await
                    .is_err()
            );
            assert!(
                cancel_stops_only_that_build(&host(false, false))
                    .await
                    .is_ok(),
                "control"
            );
        }

        #[tokio::test]
        async fn a_second_build_for_one_key_fails_the_idempotence_scenario() {
            assert!(start_is_idempotent(&host(false, true)).await.is_err());
            assert!(
                start_is_idempotent(&host(false, false)).await.is_ok(),
                "control"
            );
        }
    }
}
