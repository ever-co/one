//! The baseline kinds this plugin registers (spec 022 / H01 decision 1).
//!
//! `app` (long-running processes from images) and `zero-site` (an Ever Zero site, whose releases
//! name a render, decision 16) are real registrations. `volume`, `job` and `database` are
//! *provisional*: their owners are specs H13, H19 and H14, whose registrations replace these when
//! their plugins are installed. Until then they let an App manifest v2 (decision 18) import as
//! resources; a provisional `database` stores its spec but does not compile (nothing can run it
//! yet), so its status stays `pending-target`.
//!
//! An `app` or `stack` declares `jobs` (spec 040 / H19 decisions 2 and 3): commands run from one
//! of its processes, on a schedule or when asked. A job's schedule and zone are checked here, so a
//! spec the targets could not fire is refused when it is written.

use std::collections::BTreeMap;

use ever_one_deploy_api::workload::{
    EnvVar, InternalHost, Job, JobBackoff, JobConcurrency, JobKeep, JobShell, Mount, Port, Probe,
    ProbeKind, Probes, Process, ResourceLimits, RestartPolicy, Route, RouteHeaders, RouteProtocol,
    RouteRateLimit, RouteRedirect, RouteTimeouts, TmpfsMedium, VolumeKind, Workload,
    WorkloadVolume,
};
use ever_one_resources_api::kinds::{
    CompileError, EdgeDecl, EnvCtx, KindRegistration, OutputDecl, OutputValue, RegisterError,
    Resolver, ResourceKinds, Spec,
};
use ever_one_resources_api::schema::Problem;
use serde::Deserialize;
use serde_json::Value;

/// The `app` kind's spec schema.
pub(crate) const APP_SCHEMA: &str = include_str!("../schema/app.schema.json");
const ZERO_SITE_SCHEMA: &str = include_str!("../schema/zero-site.schema.json");

/// The `stack` kind (spec 026 / H05 decision 17): several processes deployed together on their
/// environment's network, starting in dependency order; a Compose file imports as one. It is the
/// app kind with its processes required: the same compile, outputs and edges.
fn stack() -> KindRegistration {
    KindRegistration {
        id: "stack",
        schema: stack_schema(),
        ..APP
    }
}

/// The app kind's schema with its processes required, under the stack's id.
fn stack_schema() -> &'static str {
    static SCHEMA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| {
        let mut schema: Value = serde_json::from_str(APP_SCHEMA).unwrap_or_default();
        schema["$id"] = Value::from("https://one-docs.ever.co/schemas/kinds/stack.schema.json");
        schema["title"] = Value::from("Ever One resource kind stack");
        schema["description"] = Value::from(
            "Several processes deployed together on their environment's network, starting in dependency order (spec 026 / H05 decision 17); a Compose file imports as one. Otherwise as the app kind.",
        );
        schema["required"] = serde_json::json!(["processes"]);
        schema["properties"]["processes"]["minItems"] = Value::from(1);
        schema.to_string()
    })
}
const VOLUME_SCHEMA: &str = include_str!("../schema/volume.schema.json");
const JOB_SCHEMA: &str = include_str!("../schema/job.schema.json");
const DATABASE_SCHEMA: &str = include_str!("../schema/database.schema.json");

/// The `app` kind. Its outputs (spec H09 decision 8): `host` and `url` (its first route's first
/// host), `internal_host` (`<resource>.<environment>.internal`), `internal_url` and `port` (its
/// primary process's first port, spec 026 / H05 decision 5a; none of the three without one).
pub(crate) const APP: KindRegistration = KindRegistration::new("app", APP_SCHEMA, compile_app)
    .with_edges(app_edges)
    .with_outputs(&[
        OutputDecl {
            name: "host",
            secret: false,
        },
        OutputDecl {
            name: "url",
            secret: false,
        },
        OutputDecl {
            name: "internal_host",
            secret: false,
        },
        OutputDecl {
            name: "internal_url",
            secret: false,
        },
        OutputDecl {
            name: "port",
            secret: false,
        },
    ])
    .with_output_values(app_outputs)
    .with_console_component("resources.app")
    .with_source()
    .with_deploy()
    .with_build();

/// What an `app` resource's outputs stand for (spec H09 decision 8). Nothing secret. The internal
/// ones name the process the app answers by ([`app_answers`]): with none, they have no value, so
/// a reference to them fails the release (H09 decision 9).
fn app_outputs(spec: &Spec, cx: &EnvCtx<'_>) -> BTreeMap<String, OutputValue> {
    let mut out = BTreeMap::new();
    // The same choice as the workload's, on the spec as written: the first process with a port
    // that is no helper only the app reaches.
    let primary = spec
        .get("processes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|p| {
            p.get("ports")
                .and_then(Value::as_array)
                .is_some_and(|ports| !ports.is_empty())
                && p.get("reach").is_none_or(Value::is_null)
        });
    if let Some(primary) = primary {
        let internal_host = app_internal_host(cx);
        let port = primary.pointer("/ports/0/port").and_then(Value::as_u64);
        out.insert(
            "internal_url".into(),
            OutputValue::Plain(match port {
                Some(p) => format!("http://{internal_host}:{p}"),
                None => format!("http://{internal_host}"),
            }),
        );
        out.insert("internal_host".into(), OutputValue::Plain(internal_host));
        if let Some(p) = port {
            out.insert("port".into(), OutputValue::Plain(p.to_string()));
        }
    }
    let host = spec
        .get("routes")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("hosts"))
        .and_then(Value::as_array)
        .and_then(|h| h.first())
        .and_then(Value::as_str);
    if let Some(h) = host {
        out.insert("host".into(), OutputValue::Plain(h.to_owned()));
        out.insert("url".into(), OutputValue::Plain(format!("https://{h}")));
    }
    out
}

/// The `zero-site` kind (spec H21 grows it into the Zero runtime adapter).
pub(crate) const ZERO_SITE: KindRegistration =
    KindRegistration::new("zero-site", ZERO_SITE_SCHEMA, compile_zero_site)
        .with_console_component("resources.zero-site");

const VOLUME: KindRegistration = KindRegistration::new("volume", VOLUME_SCHEMA, compile_volume)
    .data_bearing()
    .provisional();

const JOB: KindRegistration = KindRegistration::new("job", JOB_SCHEMA, compile_job)
    .with_edges(job_edges)
    .provisional();

const DATABASE: KindRegistration =
    KindRegistration::new("database", DATABASE_SCHEMA, compile_database)
        .data_bearing()
        .with_outputs(&[
            OutputDecl {
                name: "url",
                secret: true,
            },
            OutputDecl {
                name: "host",
                secret: false,
            },
            OutputDecl {
                name: "port",
                secret: false,
            },
            OutputDecl {
                name: "user",
                secret: false,
            },
            OutputDecl {
                name: "password",
                secret: true,
            },
        ])
        .provisional();

/// Registers the baseline kinds.
///
/// # Errors
/// A schema that does not compile (a build defect a unit test catches first).
pub(crate) fn register_baseline(kinds: &ResourceKinds) -> Result<(), RegisterError> {
    for kind in [APP, stack(), ZERO_SITE, VOLUME, JOB, DATABASE] {
        kinds.register(kind)?;
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppSpec {
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    pull_secret: Option<String>,
    #[serde(default)]
    processes: Vec<AppProcess>,
    #[serde(default)]
    routes: Vec<AppRoute>,
    #[serde(default)]
    volumes: Vec<AppVolume>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    secrets: BTreeMap<String, String>,
    #[serde(default)]
    refs: BTreeMap<String, String>,
    #[serde(default)]
    depends_on: Vec<String>,
    /// Commands run from its processes (spec 040 / H19 decision 2).
    #[serde(default)]
    jobs: Vec<AppJob>,
    /// An imported manifest's bookkeeping (spec 022 decision 19): not part of the workload.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "kept for the export; the workload does not read it"
    )]
    manifest: Option<Value>,
    /// Where the code or image comes from (spec 029 / H08): read by `sources` and the build, not
    /// by the workload (a release's images are resolved digests).
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "the source is the build's input; the workload does not read it"
    )]
    source: Option<Value>,
    /// How the resource is deployed (spec 031 / H10): read by the pipeline, not by the workload.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "the pipeline reads the deploy block; the workload does not"
    )]
    deploy: Option<Value>,
    /// How the resource is built from its source (spec 032 / H11 decisions 7 and 23): read by
    /// the builds plugin, not by the workload (a release's images are the build's digests). The
    /// kind takes the block since `.with_build()`; without this field a spec holding one did not
    /// compile.
    #[serde(default)]
    #[expect(
        dead_code,
        reason = "the builds plugin reads the build block; the workload does not"
    )]
    build: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppProcess {
    name: String,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    ports: Vec<Port>,
    #[serde(default)]
    replicas: Option<u32>,
    #[serde(default)]
    cpu_millis: Option<u32>,
    #[serde(default)]
    memory_mib: Option<u32>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    secrets: BTreeMap<String, String>,
    #[serde(default)]
    refs: BTreeMap<String, String>,
    #[serde(default)]
    probes: Option<AppProbes>,
    #[serde(default)]
    mounts: Vec<Mount>,
    #[serde(default)]
    restart: Option<RestartPolicy>,
    #[serde(default)]
    termination_grace_seconds: Option<u32>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    gpu: Option<ever_one_deploy_api::workload::GpuRequest>,
    #[serde(default)]
    runtime: Option<ever_one_deploy_api::workload::RuntimeOptions>,
    #[serde(default)]
    singleton: bool,
    #[serde(default)]
    depends_on: BTreeMap<String, String>,
    /// Spec 037 / H16 decision 16: where the node reads the process's own metrics.
    #[serde(default)]
    metrics: Option<ever_one_deploy_api::workload::AppMetrics>,
    /// Spec 089 / H68 decision 12: `app` for a helper only the app's own processes reach.
    #[serde(default)]
    reach: Option<ever_one_deploy_api::workload::Reach>,
}

/// A job of an `app` or `stack` (spec 040 / H19 decision 3): the deploy contract's [`Job`], its
/// process defaulting to the first, its variables a map of plain values (secrets and outputs are
/// the process's), its limits flat as a process's.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppJob {
    name: String,
    #[serde(default)]
    process: Option<String>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    shell: Option<JobShell>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    mounts: Option<Vec<String>>,
    #[serde(default)]
    schedule: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    concurrency: JobConcurrency,
    #[serde(default)]
    starting_deadline_s: Option<u32>,
    #[serde(default)]
    active_deadline_s: Option<u32>,
    #[serde(default)]
    retries: u32,
    #[serde(default)]
    backoff: JobBackoff,
    #[serde(default)]
    cpu_millis: Option<u32>,
    #[serde(default)]
    memory_mib: Option<u32>,
    #[serde(default)]
    keep: JobKeep,
    #[serde(default)]
    notify_on_success: bool,
    #[serde(default)]
    max_consecutive_failures: u32,
    #[serde(default)]
    mode: ever_one_deploy_api::workload::JobMode,
}

impl AppJob {
    /// The workload's job, run from `process` (the declared one it names, if any).
    fn compile(self, first: &str, process: Option<&AppProcess>) -> Job {
        let mut job = Job::new(
            self.name,
            self.process.unwrap_or_else(|| first.to_owned()),
            self.command,
        );
        job.shell = self.shell;
        job.args = self.args;
        job.env_overrides = self
            .env
            .into_iter()
            .map(|(name, value)| EnvVar {
                name,
                value: Some(value),
                secret_ref: None,
                resource_ref: None,
            })
            .collect();
        job.mounts = self.mounts;
        job.schedule = self.schedule;
        job.timezone = self.timezone;
        job.concurrency = self.concurrency;
        if let Some(s) = self.starting_deadline_s {
            job.starting_deadline_s = s;
        }
        if let Some(s) = self.active_deadline_s {
            job.active_deadline_s = s;
        }
        job.retries = self.retries;
        job.backoff = self.backoff;
        // A limit the job does not set is its process's.
        if self.cpu_millis.is_some() || self.memory_mib.is_some() {
            job.resources = Some(ResourceLimits {
                cpu_millis: self
                    .cpu_millis
                    .or(process.and_then(|p| p.cpu_millis))
                    .unwrap_or(0),
                memory_mib: self
                    .memory_mib
                    .or(process.and_then(|p| p.memory_mib))
                    .unwrap_or(0),
                ephemeral_mib: None,
                gpu: None,
            });
        }
        job.keep = self.keep;
        job.notify_on_success = self.notify_on_success;
        job.max_consecutive_failures = self.max_consecutive_failures;
        job.mode = self.mode;
        job
    }
}

/// What is wrong with `job`'s schedule and zone (the schedule contract's grammar, spec 040 / H19
/// decision 4), under `at`.
fn schedule_problems(job: &Job, at: &str) -> Vec<Problem> {
    let mut out = Vec::new();
    if let Some(cron) = &job.schedule
        && let Err(e) = ever_one_schedule_api::Cron::parse(cron)
    {
        out.push(Problem::new(format!("{at}/schedule"), e.to_string()));
    }
    if let Some(zone) = &job.timezone
        && let Err(e) = ever_one_schedule_api::Zone::parse(zone)
    {
        out.push(Problem::new(format!("{at}/timezone"), e.to_string()));
    }
    out
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppProbes {
    #[serde(default)]
    port: Option<String>,
    #[serde(default)]
    liveness: Option<String>,
    #[serde(default)]
    readiness: Option<String>,
    #[serde(default)]
    startup: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppRoute {
    name: String,
    process: String,
    port: String,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    sse: bool,
    #[serde(default)]
    body_limit: Option<u64>,
    #[serde(default)]
    auth: Option<ever_one_deploy_api::workload::RouteAuth>,
    // Spec H06 decision 4: the route's options, as the workload has them.
    #[serde(default)]
    strip_prefix: bool,
    #[serde(default)]
    add_prefix: Option<String>,
    #[serde(default)]
    protocol: RouteProtocol,
    #[serde(default)]
    websocket: Option<bool>,
    #[serde(default)]
    timeouts: Option<RouteTimeouts>,
    #[serde(default)]
    compression: Option<bool>,
    #[serde(default)]
    headers: RouteHeaders,
    #[serde(default)]
    redirects: Vec<RouteRedirect>,
    #[serde(default)]
    ip_allow: Vec<String>,
    #[serde(default)]
    public_paths: Vec<String>,
    #[serde(default)]
    rate_limit: Option<RouteRateLimit>,
    #[serde(default)]
    error_pages: std::collections::BTreeMap<u16, String>,
    // Spec 037 / H16 decision 21.
    #[serde(default)]
    access_log: ever_one_deploy_api::workload::RouteAccessLog,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppVolume {
    name: String,
    /// `named` when absent (spec 034 / H13 decision 1).
    #[serde(default)]
    kind: VolumeKind,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    size_mib: Option<u32>,
    #[serde(default)]
    host_path: Option<String>,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    medium: Option<TmpfsMedium>,
}

impl AppVolume {
    /// The workload's volume: a volume from before H13 (a name, a resource, a size) compiles
    /// as it did, so its workload keeps its hash.
    fn compile(self) -> WorkloadVolume {
        let mut volume = WorkloadVolume::named(self.name, self.resource, self.size_mib);
        volume.kind = self.kind;
        volume.host_path = self.host_path;
        volume.read_only = self.read_only;
        volume.medium = self.medium;
        volume
    }
}

fn parse<T: serde::de::DeserializeOwned>(spec: &Spec) -> Result<T, CompileError> {
    serde_json::from_value(spec.clone()).map_err(|e| vec![Problem::new("", e.to_string())])
}

fn http_probe(path: &str, port: Option<&String>) -> Probe {
    Probe {
        kind: ProbeKind::Http,
        port: port.cloned(),
        path: Some(path.to_owned()),
        command: Vec::new(),
        period_seconds: 10,
        timeout_seconds: 5,
        failure_threshold: 3,
    }
}

/// The environment of one process: shared entries first, the process's own win.
fn env_of(
    shared: [&BTreeMap<String, String>; 3],
    own: [&BTreeMap<String, String>; 3],
    at: &str,
    refs: &dyn Resolver,
    problems: &mut Vec<Problem>,
) -> Vec<EnvVar> {
    let mut vars: BTreeMap<String, EnvVar> = BTreeMap::new();
    for [values, secrets, outputs] in [shared, own] {
        for (name, value) in values {
            vars.insert(
                name.clone(),
                EnvVar {
                    name: name.clone(),
                    value: Some(value.clone()),
                    secret_ref: None,
                    resource_ref: None,
                },
            );
        }
        for (name, secret) in secrets {
            vars.insert(
                name.clone(),
                EnvVar {
                    name: name.clone(),
                    value: None,
                    secret_ref: Some(ever_one_deploy_api::workload::SecretRef::named(
                        secret.clone(),
                    )),
                    resource_ref: None,
                },
            );
        }
        for (name, reference) in outputs {
            // `db.url`: resolved to a secret reference at release time, never a value.
            let resolved = reference
                .split_once('.')
                .and_then(|(resource, output)| refs.output(resource, output));
            match resolved {
                Some(secret) => {
                    vars.insert(
                        name.clone(),
                        EnvVar {
                            name: name.clone(),
                            value: None,
                            secret_ref: Some(secret),
                            resource_ref: None,
                        },
                    );
                }
                None => problems.push(Problem::new(
                    format!("{at}/refs/{name}"),
                    // Spec 035 / H14: an output that exists but answers where this one
                    // cannot reach says so.
                    reference
                        .split_once('.')
                        .and_then(|(resource, output)| refs.refusal(resource, output))
                        .unwrap_or_else(|| {
                            format!(
                                "`{reference}` is not an output of a resource in this environment"
                            )
                        }),
                )),
            }
        }
    }
    vars.into_values().collect()
}

/// One process of an `app` spec, or `None` (with the problems recorded) when it cannot compile.
fn app_process(
    app: &AppSpec,
    p: &AppProcess,
    at: &str,
    refs: &dyn Resolver,
    problems: &mut Vec<Problem>,
) -> Option<Process> {
    let Some(reference) = p.image.as_ref().or(app.image.as_ref()) else {
        problems.push(Problem::new(
            at,
            "a process needs an image (its own or the app's)",
        ));
        return None;
    };
    let Some(image) = refs.image(reference) else {
        problems.push(Problem::new(
            format!("{at}/image"),
            format!("`{reference}` does not resolve to a digest"),
        ));
        return None;
    };
    let env = env_of(
        [&app.env, &app.secrets, &app.refs],
        [&p.env, &p.secrets, &p.refs],
        at,
        refs,
        problems,
    );
    // The typed runtime options are checked here, so a spec with a host-wide kernel parameter
    // or a malformed device is refused when it is written, not at rollout (spec 026 / H05).
    if let Some(runtime) = &p.runtime {
        let before = problems.len();
        for (pointer, message) in runtime.problems() {
            problems.push(Problem::new(format!("{at}/runtime{pointer}"), message));
        }
        if problems.len() > before {
            return None;
        }
    }
    if p.gpu == Some(ever_one_deploy_api::workload::GpuRequest::Count(0)) {
        problems.push(Problem::new(
            format!("{at}/gpu"),
            "a GPU request is `all` or a count of 1 or more",
        ));
        return None;
    }
    let probes = p.probes.as_ref().map_or_else(Probes::default, |probes| {
        let port = probes
            .port
            .as_ref()
            .or(p.ports.first().map(|port| &port.name));
        Probes {
            startup: probes.startup.as_deref().map(|path| http_probe(path, port)),
            liveness: probes
                .liveness
                .as_deref()
                .map(|path| http_probe(path, port)),
            readiness: probes
                .readiness
                .as_deref()
                .map(|path| http_probe(path, port)),
        }
    });
    Some(Process {
        name: p.name.clone(),
        image,
        command: p.command.clone(),
        args: p.args.clone(),
        env,
        ports: p.ports.clone(),
        probes,
        resources: ResourceLimits {
            cpu_millis: p.cpu_millis.unwrap_or(0),
            memory_mib: p.memory_mib.unwrap_or(0),
            ephemeral_mib: None,
            gpu: p.gpu,
        },
        replicas: p.replicas.unwrap_or(1),
        restart: p.restart.unwrap_or_default(),
        mounts: p.mounts.clone(),
        user: p.user.clone(),
        termination_grace_seconds: p.termination_grace_seconds.unwrap_or(30),
        files: Vec::new(),
        autoscale: None,
        runtime: p.runtime.clone(),
        singleton: p.singleton,
        depends_on: p
            .depends_on
            .iter()
            .map(
                |(process, condition)| ever_one_deploy_api::workload::ProcessDependency {
                    process: process.clone(),
                    condition: if condition == "healthy" {
                        ever_one_deploy_api::workload::StartCondition::Healthy
                    } else {
                        ever_one_deploy_api::workload::StartCondition::Started
                    },
                },
            )
            .collect(),
        metrics: p.metrics.clone(),
        reach: p.reach,
    })
}

/// The host an app answers on inside its environment (its output `internal_host`).
fn app_internal_host(cx: &EnvCtx<'_>) -> String {
    format!("{}.{}.internal", cx.resource, cx.environment)
}

/// Where an app answers inside its environment (spec 026 / H05 decision 5a): on the host its
/// outputs name, by its primary process, the first with a port that is no helper only the app
/// reaches (spec 089 / H68 decision 12; an App document's primary component, the one without
/// `reach`). Its outputs `internal_url` and `port` take that process's first port. With no such
/// process the app answers on no internal host.
fn app_answers(cx: &EnvCtx<'_>, processes: &[Process]) -> Option<InternalHost> {
    processes
        .iter()
        .find(|p| !p.ports.is_empty() && p.reach.is_none())
        .map(|p| InternalHost {
            host: app_internal_host(cx),
            process: p.name.clone(),
        })
}

fn compile_app(
    spec: &Spec,
    cx: &EnvCtx<'_>,
    refs: &dyn Resolver,
) -> Result<Workload, CompileError> {
    let app: AppSpec = parse(spec)?;
    let mut problems = Vec::new();
    let default_process = [AppProcess {
        name: cx.resource.to_owned(),
        ..AppProcess::default()
    }];
    let declared: &[AppProcess] = if app.processes.is_empty() {
        &default_process
    } else {
        &app.processes
    };
    let processes: Vec<Process> = declared
        .iter()
        .enumerate()
        .filter_map(|(i, p)| app_process(&app, p, &format!("/processes/{i}"), refs, &mut problems))
        .collect();
    // Spec 089 / H68 decision 12: an app with a helper only it reaches that answers on a port has
    // a network of its own on a server, named by the app.
    let app_network = processes
        .iter()
        .any(|p| p.reach.is_some() && !p.ports.is_empty())
        .then(|| cx.resource.to_owned());
    let first = declared.first().map_or(cx.resource, |p| p.name.as_str());
    let jobs: Vec<Job> = app
        .jobs
        .into_iter()
        .map(|j| {
            let named = j.process.as_deref().unwrap_or(first);
            let process = declared.iter().find(|p| p.name == named);
            j.compile(first, process)
        })
        .collect();
    for (j, job) in jobs.iter().enumerate() {
        problems.extend(schedule_problems(job, &format!("/jobs/{j}")));
    }
    // The gate process rolls out first, so it must be one of them.
    if let Some(gate) = spec.pointer("/deploy/rollout/gate").and_then(Value::as_str)
        && !declared.iter().any(|p| p.name == gate)
    {
        problems.push(Problem::new(
            "/deploy/rollout/gate",
            format!("`{gate}` is not one of the processes"),
        ));
    }
    // Spec 026 / H05 decision 5: where the app answers inside its environment.
    let internal_host = app_answers(cx, &processes);
    let workload = Workload {
        processes,
        routes: app
            .routes
            .into_iter()
            .map(|r| Route {
                name: r.name,
                hosts: r.hosts,
                path: r.path.unwrap_or_else(|| "/".to_owned()),
                process: r.process,
                port: r.port,
                sse: r.sse,
                body_limit: r.body_limit,
                auth: r.auth.unwrap_or_default(),
                strip_prefix: r.strip_prefix,
                add_prefix: r.add_prefix,
                protocol: r.protocol,
                websocket: r.websocket.unwrap_or(true),
                timeouts: r.timeouts,
                compression: r.compression,
                headers: r.headers,
                redirects: r.redirects,
                ip_allow: r.ip_allow,
                public_paths: r.public_paths,
                rate_limit: r.rate_limit,
                error_pages: r.error_pages,
                access_log: r.access_log,
            })
            .collect(),
        // Layer-4 routes come from kinds that build them (a database's exposure, spec 035 / H14).
        l4_routes: Vec::new(),
        volumes: app.volumes.into_iter().map(AppVolume::compile).collect(),
        jobs,
        depends_on: app.depends_on,
        render: None,
        cluster_objects: Vec::new(),
        app_network,
        app_host: None,
        internal_host,
    };
    // The pull secret is a reference the target uses to pull; it is never part of a process.
    let _ = app.pull_secret;
    problems.extend(
        workload
            .problems()
            .into_iter()
            .map(|p| Problem::new(p.pointer, p.message)),
    );
    if problems.is_empty() {
        Ok(workload)
    } else {
        Err(problems)
    }
}

fn app_edges(spec: &Spec) -> Vec<EdgeDecl> {
    let mut out: Vec<EdgeDecl> = spec
        .get("depends_on")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|to| EdgeDecl {
            to: to.to_owned(),
            kind: "depends-on".into(),
        })
        .collect();
    for volume in spec
        .get("volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(to) = volume.get("resource").and_then(Value::as_str) {
            out.push(EdgeDecl {
                to: to.to_owned(),
                kind: "mounts".into(),
            });
        }
    }
    out
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "every kind's compile function has the same signature"
)]
fn compile_zero_site(
    _spec: &Spec,
    _cx: &EnvCtx<'_>,
    _refs: &dyn Resolver,
) -> Result<Workload, CompileError> {
    // A Zero site's workload is its render, named by each release (decision 16).
    Ok(Workload::empty())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeSpec {
    #[serde(default)]
    size_mib: Option<u32>,
}

fn compile_volume(
    spec: &Spec,
    cx: &EnvCtx<'_>,
    _refs: &dyn Resolver,
) -> Result<Workload, CompileError> {
    let volume: VolumeSpec = parse(spec)?;
    let mut workload = Workload::empty();
    workload.volumes.push(WorkloadVolume::named(
        cx.resource.to_owned(),
        None,
        volume.size_mib,
    ));
    Ok(workload)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobSpec {
    image: String,
    command: Vec<String>,
    #[serde(default)]
    schedule: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    max_consecutive_failures: u32,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    secrets: BTreeMap<String, String>,
    #[serde(default)]
    refs: BTreeMap<String, String>,
    #[serde(default)]
    app: Option<String>,
}

fn compile_job(
    spec: &Spec,
    cx: &EnvCtx<'_>,
    refs: &dyn Resolver,
) -> Result<Workload, CompileError> {
    let job: JobSpec = parse(spec)?;
    let mut problems = Vec::new();
    let Some(image) = refs.image(&job.image) else {
        return Err(vec![Problem::new(
            "/image",
            format!("`{}` does not resolve to a digest", job.image),
        )]);
    };
    let empty = BTreeMap::new();
    let env = env_of(
        [&empty, &empty, &empty],
        [&job.env, &job.secrets, &job.refs],
        "",
        refs,
        &mut problems,
    );
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut workload = Workload::empty();
    workload.processes.push(Process {
        name: cx.resource.to_owned(),
        image,
        command: Vec::new(),
        args: Vec::new(),
        env,
        ports: Vec::new(),
        probes: Probes::default(),
        resources: ResourceLimits::default(),
        // A job's process never runs on its own: the job starts it.
        replicas: 0,
        restart: RestartPolicy::Never,
        mounts: Vec::new(),
        user: None,
        termination_grace_seconds: 30,
        files: Vec::new(),
        autoscale: None,
        runtime: None,
        singleton: false,
        depends_on: Vec::new(),
        metrics: None,
        reach: None,
    });
    let mut lowered = Job::new(cx.resource, cx.resource, job.command);
    lowered.schedule = job.schedule;
    lowered.timezone = job.timezone;
    lowered.max_consecutive_failures = job.max_consecutive_failures;
    let problems = schedule_problems(&lowered, "");
    if !problems.is_empty() {
        return Err(problems);
    }
    workload.jobs.push(lowered);
    workload.depends_on.extend(job.app);
    Ok(workload)
}

fn job_edges(spec: &Spec) -> Vec<EdgeDecl> {
    spec.get("app")
        .and_then(Value::as_str)
        .map(|to| {
            vec![EdgeDecl {
                to: to.to_owned(),
                kind: "runs-with".into(),
            }]
        })
        .unwrap_or_default()
}

fn compile_database(
    _spec: &Spec,
    _cx: &EnvCtx<'_>,
    _refs: &dyn Resolver,
) -> Result<Workload, CompileError> {
    Err(vec![Problem::new(
        "",
        "managed database engines are not installed on this platform yet (spec H14); the \
         resource is stored and waits for a target",
    )])
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::{ImageRef, SecretRef};
    use ever_one_resources_api::kinds::{EnvCtx, Resolver, ResourceKinds};
    use ever_one_resources_api::model::EnvironmentKind;
    use serde_json::{Value, json};

    use super::register_baseline;

    struct Refs;

    impl Resolver for Refs {
        fn image(&self, reference: &str) -> Option<ImageRef> {
            let (name, _tag) = reference.rsplit_once(':')?;
            let (registry, repository) = name.split_once('/')?;
            Some(ImageRef {
                registry: registry.into(),
                repository: repository.into(),
                digest: format!("sha256:{}", "a".repeat(64)),
            })
        }

        fn output(&self, resource: &str, output: &str) -> Option<SecretRef> {
            (resource == "db")
                .then(|| SecretRef::named(format!("RESOURCE_DB_{}", output.to_uppercase())))
        }
    }

    fn cx() -> EnvCtx<'static> {
        EnvCtx {
            workspace: WorkspaceId::new(),
            project_id: "p",
            environment: "production",
            environment_kind: EnvironmentKind::Production,
            resource: "web",
            cluster_namespace: None,
        }
    }

    #[test]
    fn the_baseline_kinds_register() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        assert_eq!(
            kinds.ids(),
            vec!["app", "database", "job", "stack", "volume", "zero-site"]
        );
        // A real registration of a provisional kind replaces it (spec H14 installing).
        let real = ever_one_resources_api::KindRegistration::new(
            "database",
            r#"{ "type": "object" }"#,
            super::compile_database,
        );
        kinds.register(real).unwrap();
        assert!(!kinds.get("database").unwrap().provisional);
    }

    /// Spec 037 / H16 decision 16: a process's `metrics` reach its workload's process; the
    /// schema refuses a port out of range and an unknown field.
    #[test]
    fn an_apps_metrics_endpoint_reaches_its_process() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({
            "image": "ghcr.io/acme/shop:1.4",
            "processes": [
                { "name": "web", "metrics": { "port": 9100, "path": "/internal/metrics" } },
                { "name": "worker", "metrics": { "port": 9101 } },
                { "name": "cron" },
            ],
        });
        assert_eq!(kinds.validate("app", &spec).unwrap(), Vec::new());
        let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
        let metrics: Vec<Option<(u16, String)>> = w
            .processes
            .iter()
            .map(|p| p.metrics.as_ref().map(|m| (m.port, m.path.clone())))
            .collect();
        assert_eq!(
            metrics,
            [
                Some((9100, "/internal/metrics".to_owned())),
                Some((9101, "/metrics".to_owned())),
                None,
            ]
        );
        for bad in [
            json!({ "port": 0 }),
            json!({ "port": 9100, "path": "metrics" }),
            json!({ "port": 9100, "scheme": "https" }),
        ] {
            let spec = json!({ "image": "ghcr.io/acme/shop:1.4", "processes": [{ "name": "web", "metrics": bad }] });
            assert!(!kinds.validate("app", &spec).unwrap().is_empty(), "{bad}");
        }
    }

    /// Spec 034 / H13 decision 1: an app declares bind and tmpfs volumes and a mount's sub-path
    /// and owner; a volume from before H13 compiles to the same workload; the contract's rules
    /// still refuse what does not fit a kind.
    #[test]
    fn an_app_declares_bind_and_tmpfs_volumes_and_old_volumes_keep_their_hash() {
        use ever_one_deploy_api::workload::{TmpfsMedium, VolumeKind, Workload, WorkloadVolume};

        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({
            "image": "ghcr.io/acme/shop:1.4",
            "volumes": [
                { "name": "host", "kind": "bind", "host_path": "/srv/shop", "read_only": true },
                { "name": "cache", "kind": "tmpfs", "medium": "disk", "size_mib": 512 },
            ],
            "processes": [{ "name": "web", "mounts": [
                { "volume": "host", "path": "/srv", "sub_path": "static" },
                { "volume": "cache", "path": "/cache", "uid": 1000, "gid": 1000, "mode": 448 },
            ] }],
        });
        assert_eq!(kinds.validate("app", &spec).unwrap(), Vec::new());
        let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
        let (host, cache) = (&w.volumes[0], &w.volumes[1]);
        assert_eq!(
            (host.kind, host.host_path.as_deref(), host.read_only),
            (VolumeKind::Bind, Some("/srv/shop"), true)
        );
        assert_eq!(
            (cache.kind, cache.medium, cache.size_mib),
            (VolumeKind::Tmpfs, Some(TmpfsMedium::Disk), Some(512))
        );
        let mounts = &w.processes[0].mounts;
        assert_eq!(mounts[0].sub_path.as_deref(), Some("static"));
        assert_eq!(
            (mounts[1].uid, mounts[1].gid, mounts[1].mode),
            (Some(1000), Some(1000), Some(0o700))
        );

        // A volume from before H13 keeps its workload, so its hash.
        let old = json!({ "image": "ghcr.io/acme/shop:1.4",
                          "volumes": [{ "name": "data", "resource": "db-data", "size_mib": 64 }] });
        let w = kinds.compile("app", &old, &cx(), &Refs).unwrap().unwrap();
        let mut before = w.clone();
        before.volumes = vec![WorkloadVolume::named(
            "data",
            Some("db-data".into()),
            Some(64),
        )];
        assert_eq!(Workload::hash(&w), Workload::hash(&before));

        // The schema refuses a kind it does not know and a relative host path; the contract
        // refuses fields of another kind.
        for bad in [
            json!({ "name": "x", "kind": "nfs" }),
            json!({ "name": "x", "kind": "bind", "host_path": "srv" }),
        ] {
            let spec = json!({ "image": "ghcr.io/acme/shop:1.4", "volumes": [bad] });
            assert!(!kinds.validate("app", &spec).unwrap().is_empty(), "{spec}");
        }
        let mixed = json!({ "image": "ghcr.io/acme/shop:1.4", "volumes": [
            { "name": "x", "kind": "bind", "host_path": "/srv", "resource": "db-data" }
        ] });
        let problems = kinds
            .compile("app", &mixed, &cx(), &Refs)
            .unwrap()
            .unwrap_err();
        assert!(
            problems[0].pointer.starts_with("/volumes/0"),
            "{problems:?}"
        );
    }

    /// Scenario 1's resource: `web`, kind `app`, from `ghcr.io/acme/shop:1.4`.
    #[test]
    fn an_app_from_one_image_compiles_to_one_process() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({ "image": "ghcr.io/acme/shop:1.4" });
        assert!(kinds.validate("app", &spec).unwrap().is_empty());
        let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
        assert_eq!(w.processes.len(), 1);
        assert_eq!(w.processes[0].name, "web");
        assert_eq!(w.processes[0].image.repository, "acme/shop");
    }

    /// Spec 026 / H05 decision 5a: an app answers inside its environment by its primary process,
    /// its first process with a port that is not a helper only the app reaches. Its outputs name
    /// that process: `internal_host`, and `internal_url` and `port` with its first port. A process
    /// without a port listed before it does not stand in its way.
    #[test]
    fn an_app_answers_by_its_primary_process() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        for processes in [
            json!([
                { "name": "web", "ports": [{ "name": "http", "port": 8080 }] },
                { "name": "worker" },
            ]),
            json!([
                { "name": "worker" },
                { "name": "web", "ports": [{ "name": "http", "port": 8080 }] },
            ]),
        ] {
            let spec = json!({ "image": "ghcr.io/acme/shop:1.4", "processes": processes });
            assert!(kinds.validate("app", &spec).unwrap().is_empty());
            let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
            let internal = w.internal_host.clone().unwrap();
            assert_eq!(internal.host, "web.production.internal");
            assert_eq!(internal.process, "web");
            assert_eq!(
                plain_outputs(&spec),
                internal_outputs("web.production.internal", 8080),
                "{spec}"
            );
            assert!(w.problems().is_empty(), "{:?}", w.problems());
        }
    }

    /// The `internal_host`, `internal_url` and `port` outputs of an app spec, as plain text.
    fn plain_outputs(spec: &Value) -> BTreeMap<String, String> {
        use ever_one_resources_api::kinds::OutputValue;

        super::app_outputs(spec, &cx())
            .into_iter()
            .filter(|(name, _)| ["internal_host", "internal_url", "port"].contains(&name.as_str()))
            .map(|(name, value)| match value {
                OutputValue::Plain(text) => (name, text),
                OutputValue::Secret(_) => panic!("`{name}` is a secret"),
            })
            .collect()
    }

    /// The three outputs of an app that answers on `host` at `port`.
    fn internal_outputs(host: &str, port: u16) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("internal_host".to_owned(), host.to_owned()),
            ("internal_url".to_owned(), format!("http://{host}:{port}")),
            ("port".to_owned(), port.to_string()),
        ])
    }

    /// Spec 089 / H68 decision 12 with spec 026 / H05 decision 5a: an App document whose
    /// `domains.primaryComponent` names a later component lists a helper only the app reaches
    /// first. The app answers by its primary process all the same, never by the helper: its
    /// internal host, `internal_url` and `port` are `web`'s, as its workload says.
    #[test]
    fn an_app_whose_first_process_is_an_app_only_helper_answers_by_its_primary_process() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({
            "image": "ghcr.io/acme/shop:1.4",
            "processes": [
                { "name": "search", "ports": [{ "name": "http", "port": 7700 }], "reach": "app" },
                { "name": "web", "ports": [{ "name": "http", "port": 3000 }] },
            ],
            "routes": [{ "name": "web", "process": "web", "port": "http" }],
        });
        assert!(kinds.validate("app", &spec).unwrap().is_empty());
        let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
        let internal = w.internal_host.clone().unwrap();
        assert_eq!(internal.host, "web.production.internal");
        assert_eq!(internal.process, "web");
        assert_eq!(
            plain_outputs(&spec),
            internal_outputs("web.production.internal", 3000)
        );
        assert_eq!(
            w.app_network.as_deref(),
            Some("web"),
            "the helper has a network"
        );
        assert!(w.problems().is_empty(), "{:?}", w.problems());
    }

    /// Spec 026 / H05 decision 5a: an app with no process that answers (none has a port, or each
    /// that has one is a helper only the app reaches) names no internal host, and its outputs
    /// `internal_host`, `internal_url` and `port` have no value: a reference to them fails the
    /// release (H09 decision 9) rather than naming a host nothing answers on.
    #[test]
    fn an_app_with_no_primary_process_has_no_internal_outputs() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        for spec in [
            json!({ "image": "ghcr.io/acme/shop:1.4" }),
            json!({ "image": "ghcr.io/acme/shop:1.4", "processes": [{ "name": "worker" }] }),
            json!({
                "image": "ghcr.io/acme/shop:1.4",
                "processes": [
                    { "name": "search", "ports": [{ "name": "http", "port": 7700 }], "reach": "app" },
                    { "name": "worker" },
                ],
            }),
        ] {
            let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
            assert_eq!(w.internal_host, None, "{spec}");
            assert!(plain_outputs(&spec).is_empty(), "{spec}");
            assert!(w.problems().is_empty(), "{:?}", w.problems());
        }
    }

    /// Spec 026 / H05 decision 5a: in every order of a helper only the app reaches, a process
    /// without a port and two with ports, the outputs name the process the workload answers by,
    /// with that process's first port, and it is the first of the order with a port that is no
    /// helper.
    #[test]
    fn an_apps_outputs_name_the_process_its_workload_answers_by() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let all = [
            json!({ "name": "search", "ports": [{ "name": "http", "port": 7700 }], "reach": "app" }),
            json!({ "name": "worker" }),
            json!({
                "name": "web",
                "ports": [{ "name": "http", "port": 3000 }, { "name": "admin", "port": 3001 }],
            }),
            json!({ "name": "api", "ports": [{ "name": "http", "port": 4000 }] }),
        ];
        let n = all.len();
        let mut orders = 0;
        for order in (0..n.pow(4)).map(|k| [k % n, k / n % n, k / (n * n) % n, k / (n * n * n)]) {
            if (0..n).any(|i| !order.contains(&i)) {
                continue;
            }
            orders += 1;
            let processes: Vec<Value> = order.iter().map(|&i| all[i].clone()).collect();
            let expected = processes
                .iter()
                .find(|p| p.get("ports").is_some() && p.get("reach").is_none())
                .and_then(|p| p["name"].as_str())
                .unwrap();
            let spec = json!({ "image": "ghcr.io/acme/shop:1.4", "processes": processes });
            let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
            let internal = w.internal_host.clone().unwrap();
            assert_eq!(internal.process, expected, "{spec}");
            let answering = w.processes.iter().find(|p| p.name == expected).unwrap();
            assert_eq!(
                plain_outputs(&spec),
                internal_outputs(&internal.host, answering.ports[0].port),
                "{spec}"
            );
        }
        assert_eq!(orders, 24);
    }

    /// Spec 026 / H05 decision 17: a stack is processes deployed together, each waiting for the
    /// ones it depends on; a stack without processes is refused.
    #[test]
    fn a_stack_compiles_its_processes_with_their_dependencies() {
        use ever_one_deploy_api::workload::{ProcessDependency, StartCondition};

        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({
            "processes": [
                { "name": "web", "image": "ghcr.io/acme/web:1", "depends_on": { "db": "healthy", "queue": "started" } },
                { "name": "db", "image": "ghcr.io/acme/db:16" },
                { "name": "queue", "image": "ghcr.io/acme/queue:7" },
            ]
        });
        assert!(kinds.validate("stack", &spec).unwrap().is_empty());
        let w = kinds
            .compile("stack", &spec, &cx(), &Refs)
            .unwrap()
            .unwrap();
        assert_eq!(w.processes.len(), 3);
        assert_eq!(
            w.processes[0].depends_on,
            [
                ProcessDependency {
                    process: "db".into(),
                    condition: StartCondition::Healthy
                },
                ProcessDependency {
                    process: "queue".into(),
                    condition: StartCondition::Started
                },
            ]
        );
        assert!(w.processes[1].depends_on.is_empty());
        assert!(w.problems().is_empty(), "{:?}", w.problems());
        // No processes: refused by the schema; an unknown condition too.
        assert!(!kinds.validate("stack", &json!({})).unwrap().is_empty());
        let bad = json!({ "processes": [{ "name": "web", "image": "ghcr.io/a/b:1", "depends_on": { "db": "ready" } }] });
        assert!(!kinds.validate("stack", &bad).unwrap().is_empty());
    }

    /// `deploy.rollout.gate` names one of the stack's processes.
    #[test]
    fn a_stack_gate_names_one_of_its_processes() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let stack = |gate: &str| {
            json!({
                "processes": [
                    { "name": "migrate", "image": "ghcr.io/acme/api:1" },
                    { "name": "api", "image": "ghcr.io/acme/api:1" },
                ],
                "deploy": { "rollout": { "gate": gate } }
            })
        };
        let good = stack("migrate");
        assert!(kinds.validate("stack", &good).unwrap().is_empty());
        assert!(kinds.compile("stack", &good, &cx(), &Refs).unwrap().is_ok());
        let problems = kinds
            .compile("stack", &stack("worker"), &cx(), &Refs)
            .unwrap()
            .unwrap_err();
        assert!(
            problems.iter().any(|p| p.pointer == "/deploy/rollout/gate"),
            "{problems:?}"
        );
    }

    /// A spec holding a build block (spec 032 / H11: the app and stack kinds take one through
    /// `.with_build()`) compiles, to the workload of the same spec without it: the builds plugin
    /// reads the block, the workload does not. The app kind's compile does not refuse it as an
    /// unknown field, which would fail every release of such a resource (`spec-does-not-compile`).
    #[test]
    fn a_spec_with_a_build_block_compiles_to_the_same_workload() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let cx = cx();
        for (kind, spec, build) in [
            (
                "app",
                json!({
                    "image": "registry.example.com/acme/web:1",
                    "processes": [{ "name": "web",
                                    "ports": [{ "name": "http", "port": 8080, "expose": "public" }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }],
                }),
                json!({ "strategy": "dockerfile", "dockerfile_path": "Dockerfile" }),
            ),
            (
                "stack",
                json!({
                    "processes": [
                        { "name": "web", "image": "registry.example.com/acme/web:1" },
                        { "name": "db", "image": "registry.example.com/library/postgres:17" },
                    ],
                }),
                json!({ "strategy": "stack", "compose_file": "compose.yaml" }),
            ),
        ] {
            let mut built = spec.clone();
            built["build"] = build;
            assert!(kinds.validate(kind, &built).unwrap().is_empty(), "{kind}");
            let without = kinds.compile(kind, &spec, &cx, &Refs).unwrap().unwrap();
            let with = kinds.compile(kind, &built, &cx, &Refs).unwrap();
            assert_eq!(with.as_ref().ok(), Some(&without), "{kind}: {with:?}");
        }
    }

    #[test]
    fn references_compile_to_secret_references_never_values() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({
            "image": "ghcr.io/acme/shop:1.4",
            "env": { "MODE": "production" },
            "secrets": { "TOKEN": "SHOP_TOKEN" },
            "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080, "expose": "public" }],
                            "refs": { "DATABASE_URL": "db.url" }, "probes": { "readiness": "/healthz" } }],
            "routes": [{ "name": "web", "process": "web", "port": "http", "hosts": ["shop.example.com"] }]
        });
        let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
        let env = &w.processes[0].env;
        let url = env.iter().find(|e| e.name == "DATABASE_URL").unwrap();
        assert_eq!(url.secret_ref.as_ref().unwrap().name, "RESOURCE_DB_URL");
        assert!(url.value.is_none());
        assert_eq!(
            w.processes[0]
                .probes
                .readiness
                .as_ref()
                .unwrap()
                .port
                .as_deref(),
            Some("http")
        );
        // An output nobody has is a problem, not a silent gap.
        let bad = json!({ "image": "ghcr.io/a/b:1", "refs": { "X": "cache.url" } });
        assert!(kinds.compile("app", &bad, &cx(), &Refs).unwrap().is_err());
    }

    /// Spec 040 / H19 decisions 2 and 3: an app's jobs run from its processes (the first when
    /// none is named), with their own variables and limits; a stack takes them too; a schedule or
    /// zone the targets could not fire, or a process the app does not have, is refused.
    #[test]
    fn an_apps_jobs_run_from_its_processes_and_a_bad_schedule_is_refused() {
        use ever_one_deploy_api::workload::{JobConcurrency, JobShell};

        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({
            "image": "ghcr.io/acme/shop:1.4",
            "processes": [
                { "name": "web", "cpu_millis": 500, "memory_mib": 256 },
                { "name": "worker", "command": ["bin/work"] },
            ],
            "jobs": [
                { "name": "nightly", "command": ["bin/report"], "schedule": "0 2 * * *",
                  "timezone": "Europe/Berlin", "env": { "MODE": "full" }, "memory_mib": 512,
                  "concurrency": "replace", "keep": { "runs": 10 }, "notify_on_success": true,
                  "max_consecutive_failures": 3 },
                { "name": "vacuum", "process": "worker", "schedule": "@weekly",
                  "shell": { "interpreter": "bash", "script": "bin/vacuum && echo done" } },
                { "name": "migrate", "command": ["bin/migrate"] },
            ],
        });
        assert_eq!(kinds.validate("app", &spec).unwrap(), Vec::new());
        let w = kinds.compile("app", &spec, &cx(), &Refs).unwrap().unwrap();
        assert!(w.problems().is_empty(), "{:?}", w.problems());
        let [nightly, vacuum, migrate] = &w.jobs[..] else {
            panic!("{:?}", w.jobs)
        };
        assert_eq!(
            (nightly.process.as_str(), nightly.schedule.as_deref()),
            ("web", Some("0 2 * * *"))
        );
        assert_eq!(nightly.timezone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(nightly.env_overrides[0].value.as_deref(), Some("full"));
        let limits = nightly.resources.clone().unwrap();
        assert_eq!((limits.cpu_millis, limits.memory_mib), (500, 512));
        assert_eq!(nightly.concurrency, JobConcurrency::Replace);
        assert_eq!((nightly.keep.runs, nightly.keep.days), (10, 30));
        assert!(nightly.notify_on_success);
        assert_eq!(nightly.max_consecutive_failures, 3);
        assert_eq!(
            vacuum.max_consecutive_failures, 0,
            "never suspended on its own"
        );
        assert_eq!(vacuum.process, "worker");
        assert!(
            matches!(&vacuum.shell, Some(JobShell { script, .. }) if script.starts_with("bin/vacuum"))
        );
        assert!(vacuum.resources.is_none(), "the process's own limits");
        assert_eq!(
            (migrate.process.as_str(), migrate.schedule.as_deref()),
            ("web", None)
        );

        // A stack takes jobs too.
        let stack = json!({
            "processes": [{ "name": "api", "image": "ghcr.io/acme/api:1" }],
            "jobs": [{ "name": "cleanup", "command": ["bin/cleanup"], "schedule": "*/15 * * * *" }],
        });
        assert!(kinds.validate("stack", &stack).unwrap().is_empty());
        let w = kinds
            .compile("stack", &stack, &cx(), &Refs)
            .unwrap()
            .unwrap();
        assert_eq!(w.jobs[0].process, "api");

        // What is refused, and where.
        let refused = |job: serde_json::Value| {
            let spec = json!({ "image": "ghcr.io/acme/shop:1.4", "jobs": [job] });
            assert!(kinds.validate("app", &spec).unwrap().is_empty(), "{spec}");
            kinds
                .compile("app", &spec, &cx(), &Refs)
                .unwrap()
                .unwrap_err()
                .into_iter()
                .map(|p| p.pointer)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            refused(json!({ "name": "x", "command": ["a"], "schedule": "0 25 * * *" })),
            ["/jobs/0/schedule"]
        );
        assert_eq!(
            refused(json!({ "name": "x", "command": ["a"], "schedule": "@reboot" })),
            ["/jobs/0/schedule"]
        );
        assert_eq!(
            refused(json!({ "name": "x", "command": ["a"], "schedule": "@daily",
                            "timezone": "Mars/Olympus" })),
            ["/jobs/0/timezone"]
        );
        assert_eq!(
            refused(json!({ "name": "x", "process": "nobody", "command": ["a"] })),
            ["/jobs/0/process"]
        );
        assert_eq!(refused(json!({ "name": "x" })), ["/jobs/0/command"]);
    }

    /// An app's job inside a replica (spec 040 decision 16): compiled with its mode,
    /// refused with limits of its own (the replica's hold), and a mode that is not one refused by
    /// the schema.
    #[test]
    fn an_apps_job_runs_inside_a_replica_with_the_replicas_limits() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let exec = json!({ "image": "ghcr.io/acme/shop:1.4",
                           "jobs": [{ "name": "x", "command": ["a"], "mode": "exec" }] });
        assert!(kinds.validate("app", &exec).unwrap().is_empty());
        let w = kinds.compile("app", &exec, &cx(), &Refs).unwrap().unwrap();
        assert_eq!(w.jobs[0].mode, ever_one_deploy_api::workload::JobMode::Exec);
        let limited = json!({ "image": "ghcr.io/acme/shop:1.4",
                              "jobs": [{ "name": "x", "command": ["a"], "mode": "exec",
                                         "cpu_millis": 500 }] });
        assert!(kinds.validate("app", &limited).unwrap().is_empty());
        let pointers: Vec<String> = kinds
            .compile("app", &limited, &cx(), &Refs)
            .unwrap()
            .unwrap_err()
            .into_iter()
            .map(|p| p.pointer)
            .collect();
        assert_eq!(pointers, ["/jobs/0/resources"]);
        let bad = json!({ "image": "ghcr.io/acme/shop:1.4",
                          "jobs": [{ "name": "x", "command": ["a"], "mode": "inside" }] });
        assert!(!kinds.validate("app", &bad).unwrap().is_empty());
    }

    /// The standalone kind reads the schedule's whole grammar and a zone (spec 040 / H19
    /// decision 4), and refuses what the targets could not fire.
    #[test]
    fn a_standalone_job_takes_macros_and_a_zone() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({ "image": "ghcr.io/acme/report:1", "command": ["bin/report"],
                           "schedule": "@daily", "timezone": "America/New_York" });
        assert!(kinds.validate("job", &spec).unwrap().is_empty());
        let w = kinds.compile("job", &spec, &cx(), &Refs).unwrap().unwrap();
        assert_eq!(
            (w.jobs[0].schedule.as_deref(), w.jobs[0].timezone.as_deref()),
            (Some("@daily"), Some("America/New_York"))
        );
        let names = json!({ "image": "ghcr.io/acme/report:1", "command": ["bin/report"],
                            "schedule": "0 9 * * MON-FRI" });
        assert!(kinds.compile("job", &names, &cx(), &Refs).unwrap().is_ok());
        let bad = json!({ "image": "ghcr.io/acme/report:1", "command": ["bin/report"],
                          "schedule": "0 9 * *" });
        let problems = kinds
            .compile("job", &bad, &cx(), &Refs)
            .unwrap()
            .unwrap_err();
        assert_eq!(problems[0].pointer, "/schedule");
    }

    #[test]
    fn a_provisional_database_stores_but_does_not_compile() {
        let kinds = ResourceKinds::new();
        register_baseline(&kinds).unwrap();
        let spec = json!({ "engine": "postgres", "version": "17" });
        assert!(kinds.validate("database", &spec).unwrap().is_empty());
        assert!(
            kinds
                .compile("database", &spec, &cx(), &Refs)
                .unwrap()
                .is_err()
        );
        assert!(kinds.get("database").unwrap().data_bearing);
    }
}
