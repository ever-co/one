//! The render: an app and an environment → the files of the `fleet-v1` repository layout.
//!
//! A pure function of the manifest and production's image pins ([`Pins`]), so its output is committed
//! as a fixture and diffed in review.
//! The objects follow one pattern for every app: a `ConfigMap` and an
//! `ExternalSecret` over the `openbao` `ClusterSecretStore` (both in sync wave -2), a Deployment per
//! process (uid 10001, non-root, seccomp `RuntimeDefault`, every capability dropped, no service
//! account token, `ghcr-pull`, `/healthz` + `/readyz` probes), a Service per process with ports,
//! an Ingress per route (a streaming route gets the SSE annotations), the `kustomization.yaml`, the
//! Argo CD Application, the CNPG `Database` on the shared cluster, and a README of the steps left to
//! do by hand.
//!
//! Dev and stage run the environment's tag, and their Application has the Image Updater's digest
//! strategy. Production runs digests only, and its Application has no Image Updater annotation:
//! nothing moves production but a commit that changes a digest.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::json::pretty;
use super::manifest::{AppManifest, DatabaseMode, Env, Pooler, Process, Route};
use super::pins::Pins;
use super::readme;

/// The deployment repository: the Git repository Argo CD reads the rendered applications and app
/// folders from. An installation names its own (the apps plugin's `gitops_repo` setting, or
/// `ever-one apps render --gitops-repo`); there is no default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// Its Git URL, as Argo CD knows it (an Application's `repoURL`).
    pub url: String,
    /// The Image Updater's write-back credentials in dev and stage, `<namespace>/<secret>`. `None`
    /// writes back with the credentials Argo CD holds for the repository.
    pub write_back_secret: Option<String>,
}

impl Repo {
    /// The repository the committed examples name (`examples/apps/rendered`).
    pub const EXAMPLE_URL: &'static str = "https://git.example.com/acme/deploy.git";

    /// The repository of the committed examples.
    #[must_use]
    pub fn example() -> Self {
        Self {
            url: Self::EXAMPLE_URL.to_owned(),
            write_back_secret: None,
        }
    }

    /// The Image Updater's `write-back-method` annotation.
    fn write_back(&self) -> String {
        self.write_back_secret
            .as_deref()
            .map_or_else(|| "git".to_owned(), |secret| format!("git:secret:{secret}"))
    }
}

/// The files of one environment: path (relative, `/`-separated) → contents. `pins` are read in
/// production only.
///
/// # Errors
/// Production, with an image that has no digest in `pins` ([`Pins::images`]).
pub fn render(
    app: &AppManifest,
    env: Env,
    repo: &Repo,
    pins: &Pins,
) -> Result<BTreeMap<String, String>, String> {
    let images = pins.images(app, env)?;
    let ns = app.namespace(env);
    let dir = format!("apps/{ns}");
    let mut files = BTreeMap::new();
    let mut resources = Vec::new();
    let mut put = |files: &mut BTreeMap<String, String>, name: String, value: &Value| {
        files.insert(format!("{dir}/{name}"), pretty(value));
        resources.push(name);
    };

    let config = app.env.resolved(env);
    if !config.is_empty() {
        put(
            &mut files,
            format!("cm-{}.json", config_name(app)),
            &config_map(app, env, &config),
        );
    }
    if app.secrets.is_some() {
        put(
            &mut files,
            format!("externalsecret-{}.json", secret_name(app)),
            &external_secret(app, env),
        );
    }
    for process in &app.processes {
        put(
            &mut files,
            format!("deploy-{}.json", process.name),
            &deployment(app, env, process, &images, !config.is_empty()),
        );
        if !process.ports.is_empty() {
            put(
                &mut files,
                format!("svc-{}.json", process.name),
                &service(app, env, process),
            );
        }
    }
    for (route, host) in app.served_routes(env) {
        if let Some(process) = app.process(&route.process) {
            put(
                &mut files,
                format!("ing-{}.json", route.name),
                &ingress(app, env, route, process, host),
            );
        }
    }
    files.insert(
        format!("{dir}/kustomization.yaml"),
        kustomization(app, env, &resources),
    );
    files.insert(
        format!("{dir}/README.md"),
        readme::readme(app, env, repo, &images),
    );
    files.insert(
        format!("argocd/applications/{ns}.json"),
        pretty(&application(app, env, repo)),
    );
    if let Some(db) = &app.database
        && db.mode == DatabaseMode::SharedCluster
    {
        files.insert(
            format!("apps/databases/database-{ns}.json"),
            pretty(&json!({
                "apiVersion": "postgresql.cnpg.io/v1",
                "kind": "Database",
                "metadata": { "name": ns, "namespace": "databases" },
                "spec": {
                    "cluster": { "name": db.cluster() },
                    "databaseReclaimPolicy": "retain",
                    "ensure": "present",
                    "name": db.name.get(env),
                    "owner": db.owner(env),
                },
            })),
        );
    }
    Ok(files)
}

/// Every environment's files together.
///
/// # Errors
/// As [`render`].
pub fn render_all(
    app: &AppManifest,
    repo: &Repo,
    pins: &Pins,
) -> Result<BTreeMap<String, String>, String> {
    let mut files = BTreeMap::new();
    for env in Env::ALL {
        files.extend(render(app, env, repo, pins)?);
    }
    Ok(files)
}

/// The hosts `env` serves, each once, in route order.
#[must_use]
pub fn served_hosts(app: &AppManifest, env: Env) -> Vec<&str> {
    let mut hosts: Vec<&str> = Vec::new();
    for (_, host) in app.served_routes(env) {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// `<id>-config`.
#[must_use]
pub fn config_name(app: &AppManifest) -> String {
    format!("{}-config", app.id)
}

/// `<id>-env`: the Secret the `ExternalSecret` writes.
#[must_use]
pub fn secret_name(app: &AppManifest) -> String {
    format!("{}-env", app.id)
}

/// `<id>-<process>`: the Deployment and the Service.
#[must_use]
pub fn object_name(app: &AppManifest, process: &str) -> String {
    format!("{}-{process}", app.id)
}

/// The Image Updater's alias for an image: its repository's last segment.
#[must_use]
pub fn image_alias(repository: &str) -> &str {
    repository.rsplit('/').next().unwrap_or(repository)
}

/// The secret key the pods read the pooled database URL from, when the `ExternalSecret` derives
/// one (`<url_key>_SESSION` or `<url_key>_POOLED`).
#[must_use]
pub fn pooled_url_key(app: &AppManifest) -> Option<String> {
    let db = app.database.as_ref()?;
    match db.pooler() {
        Pooler::Session => Some(format!("{}_SESSION", db.url_key())),
        Pooler::Transaction => Some(format!("{}_POOLED", db.url_key())),
        Pooler::Direct => None,
    }
}

fn part_of(app: &AppManifest) -> Value {
    json!({ "app.kubernetes.io/part-of": app.id })
}

fn labels(app: &AppManifest, process: &Process) -> Value {
    json!({
        "app.kubernetes.io/name": object_name(app, &process.name),
        "app.kubernetes.io/component": process.name,
        "app.kubernetes.io/part-of": app.id,
    })
}

fn selector(app: &AppManifest, process: &Process) -> Value {
    json!({
        "app.kubernetes.io/name": object_name(app, &process.name),
        "app.kubernetes.io/part-of": app.id,
    })
}

/// Config and secrets sync before the workloads that read them.
fn early_wave() -> Value {
    json!({ "argocd.argoproj.io/sync-wave": "-2" })
}

fn config_map(app: &AppManifest, env: Env, data: &BTreeMap<String, String>) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {
            "annotations": early_wave(),
            "labels": part_of(app),
            "name": config_name(app),
            "namespace": app.namespace(env),
        },
        "data": data,
    })
}

fn external_secret(app: &AppManifest, env: Env) -> Value {
    let Some(secrets) = &app.secrets else {
        return Value::Null;
    };
    let mut target = json!({
        "creationPolicy": "Owner",
        "deletionPolicy": "Retain",
        "name": secret_name(app),
    });
    if let (Some(db), Some(key)) = (&app.database, pooled_url_key(app)) {
        let pooler = match db.pooler() {
            Pooler::Transaction => "pooler-apps",
            Pooler::Session | Pooler::Direct => "pooler-session",
        };
        let cluster = db.cluster();
        target["template"] = json!({
            "engineVersion": "v2",
            "mergePolicy": "Merge",
            "data": {
                key: format!(
                    "{{{{ .{url} | replace \"@{cluster}-rw.databases.svc:5432/\" \"@{cluster}-{pooler}.databases.svc:5432/\" }}}}",
                    url = db.url_key()
                ),
            },
        });
    }
    json!({
        "apiVersion": "external-secrets.io/v1",
        "kind": "ExternalSecret",
        "metadata": {
            "annotations": early_wave(),
            "labels": part_of(app),
            "name": secret_name(app),
            "namespace": app.namespace(env),
        },
        "spec": {
            "dataFrom": [{
                "extract": {
                    "conversionStrategy": "Default",
                    "decodingStrategy": "None",
                    "key": secrets.path.get(env),
                    "metadataPolicy": "None",
                },
            }],
            "refreshInterval": secrets.refresh.as_deref().unwrap_or("1h"),
            "secretStoreRef": { "kind": "ClusterSecretStore", "name": "openbao" },
            "target": target,
        },
    })
}

fn probe(path: &str, port: &str, failures: u32, period: u32, timeout: u32) -> Value {
    json!({
        "httpGet": { "path": path, "port": port, "scheme": "HTTP" },
        "successThreshold": 1,
        "failureThreshold": failures,
        "periodSeconds": period,
        "timeoutSeconds": timeout,
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "one Deployment object, written out as the fleet pattern is"
)]
fn deployment(
    app: &AppManifest,
    env: Env,
    process: &Process,
    images: &BTreeMap<&str, String>,
    has_config: bool,
) -> Value {
    let mut pinned: Vec<Value> = process
        .env
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    if let (Some(db), Some(key)) = (&app.database, pooled_url_key(app)) {
        pinned.push(json!({
            "name": db.url_key(),
            "valueFrom": { "secretKeyRef": { "key": key, "name": secret_name(app) } },
        }));
    }
    // The Secret first and the ConfigMap last: on a duplicate key the later source wins, so the
    // Git-controlled configuration is what lands (the `env` entries above win over both).
    let mut env_from = Vec::new();
    if app.secrets.is_some() {
        env_from.push(json!({ "secretRef": { "name": secret_name(app) } }));
    }
    if has_config {
        env_from.push(json!({ "configMapRef": { "name": config_name(app) } }));
    }
    let mut container = json!({
        "name": process.name,
        "image": images.get(process.image.as_str()),
        "imagePullPolicy": "Always",
        "securityContext": {
            "allowPrivilegeEscalation": false,
            "capabilities": { "drop": ["ALL"] },
        },
        "terminationMessagePath": "/dev/termination-log",
        "terminationMessagePolicy": "File",
        "lifecycle": { "preStop": { "sleep": { "seconds": 15 } } },
        "resources": {
            "limits": { "cpu": process.resources.limits.cpu, "memory": process.resources.limits.memory },
            "requests": { "cpu": process.resources.requests.cpu, "memory": process.resources.requests.memory },
        },
    });
    if let Some(command) = &process.command {
        container["command"] = json!(command);
    }
    if !process.args.is_empty() {
        container["args"] = json!(process.args);
    }
    if !pinned.is_empty() {
        container["env"] = Value::Array(pinned);
    }
    if !env_from.is_empty() {
        container["envFrom"] = Value::Array(env_from);
    }
    if !process.ports.is_empty() {
        container["ports"] = Value::Array(
            process
                .ports
                .iter()
                .map(|p| json!({ "containerPort": p.port, "name": p.name, "protocol": "TCP" }))
                .collect(),
        );
    }
    if let Some(port) = process.probe_port() {
        let overrides = process.probes.as_ref();
        let liveness = overrides
            .and_then(|o| o.liveness.as_deref())
            .unwrap_or(&app.health.liveness);
        let readiness = overrides
            .and_then(|o| o.readiness.as_deref())
            .unwrap_or(&app.health.readiness);
        let startup = overrides
            .and_then(|o| o.startup.as_deref())
            .or(app.health.startup.as_deref())
            .unwrap_or(liveness);
        container["startupProbe"] = probe(startup, &port.name, 60, 5, 3);
        container["readinessProbe"] = probe(readiness, &port.name, 3, 10, 5);
        container["livenessProbe"] = probe(liveness, &port.name, 3, 20, 5);
    }
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "labels": labels(app, process),
            "name": object_name(app, &process.name),
            "namespace": app.namespace(env),
        },
        "spec": {
            "progressDeadlineSeconds": 600,
            "replicas": process.replicas.get(env),
            "revisionHistoryLimit": 5,
            "selector": { "matchLabels": selector(app, process) },
            "strategy": {
                "rollingUpdate": { "maxSurge": 1, "maxUnavailable": 0 },
                "type": "RollingUpdate",
            },
            "template": {
                "metadata": { "labels": labels(app, process) },
                "spec": {
                    "automountServiceAccountToken": false,
                    "containers": [container],
                    "dnsPolicy": "ClusterFirst",
                    "imagePullSecrets": [{ "name": "ghcr-pull" }],
                    "restartPolicy": "Always",
                    "schedulerName": "default-scheduler",
                    "securityContext": {
                        "fsGroup": 10001,
                        "runAsGroup": 10001,
                        "runAsNonRoot": true,
                        "runAsUser": 10001,
                        "seccompProfile": { "type": "RuntimeDefault" },
                    },
                    "terminationGracePeriodSeconds": process.termination_grace_seconds.unwrap_or(120),
                    "topologySpreadConstraints": [{
                        "labelSelector": { "matchLabels": selector(app, process) },
                        "matchLabelKeys": ["pod-template-hash"],
                        "maxSkew": 1,
                        "nodeTaintsPolicy": "Honor",
                        "topologyKey": "kubernetes.io/hostname",
                        "whenUnsatisfiable": "ScheduleAnyway",
                    }],
                },
            },
        },
    })
}

fn service(app: &AppManifest, env: Env, process: &Process) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {
            "labels": labels(app, process),
            "name": object_name(app, &process.name),
            "namespace": app.namespace(env),
        },
        "spec": {
            "ports": process.ports.iter().map(|p| json!({
                "name": p.name,
                "port": p.port,
                "protocol": "TCP",
                "targetPort": p.name,
            })).collect::<Vec<_>>(),
            "selector": selector(app, process),
            "type": "ClusterIP",
        },
    })
}

fn ingress(app: &AppManifest, env: Env, route: &Route, process: &Process, host: &str) -> Value {
    let annotations = if route.sse {
        // The nginx half of the SSE contract; the edge half (cache bypass, compression off) is a
        // hand step in the README.
        json!({
            "nginx.ingress.kubernetes.io/proxy-buffering": "off",
            "nginx.ingress.kubernetes.io/proxy-http-version": "1.1",
            "nginx.ingress.kubernetes.io/proxy-read-timeout": "3600",
            "nginx.ingress.kubernetes.io/proxy-send-timeout": "3600",
            "nginx.ingress.kubernetes.io/ssl-redirect": "false",
        })
    } else {
        json!({
            "nginx.ingress.kubernetes.io/proxy-body-size": route.body_limit.as_deref().unwrap_or("10m"),
            "nginx.ingress.kubernetes.io/ssl-redirect": "false",
        })
    };
    let port = process.port(&route.port).map_or(0, |p| p.port);
    json!({
        "apiVersion": "networking.k8s.io/v1",
        "kind": "Ingress",
        "metadata": {
            "annotations": annotations,
            "labels": labels(app, process),
            "name": format!("{}-{}", app.id, route.name),
            "namespace": app.namespace(env),
        },
        "spec": {
            "ingressClassName": "nginx",
            "rules": [{
                "host": host,
                "http": {
                    "paths": [{
                        "backend": {
                            "service": {
                                "name": object_name(app, &process.name),
                                "port": { "number": port },
                            },
                        },
                        "path": route.path,
                        "pathType": "Prefix",
                    }],
                },
            }],
        },
    })
}

/// What the render writes into every `kustomization.yaml`: `ever-one apps render --out` only
/// overwrites a folder whose `kustomization.yaml` carries it (a folder written by hand is left
/// alone).
pub const RENDER_MARKER: &str = "Rendered by `ever-one apps render`";

/// `kustomization.yaml` was written by the render: it carries [`RENDER_MARKER`] in a comment.
#[must_use]
pub fn is_rendered_kustomization(text: &str) -> bool {
    text.lines()
        .any(|line| line.starts_with('#') && line.contains(RENDER_MARKER))
}

/// The paths besides its folder `apps/<ns>/` that say an environment of an app is already in the
/// deployment repository: its Argo CD Application and its database.
#[must_use]
pub fn claimed_paths(ns: &str) -> [String; 2] {
    [
        format!("argocd/applications/{ns}.json"),
        format!("apps/databases/database-{ns}.json"),
    ]
}

/// Spec 021's ownership rule, one for `ever-one apps render --out` and a `fleet-v1` `GitOps`
/// target (spec 028 / H07): an environment whose folder has files, or whose
/// [`claimed_paths`] exist (`occupied`), is the render's only when its folder's
/// `kustomization.yaml` carries [`RENDER_MARKER`]. `Some` is the refusal, naming the folder.
#[must_use]
pub fn foreign_folder(ns: &str, occupied: bool, kustomization: Option<&str>) -> Option<String> {
    let ours = kustomization.is_some_and(is_rendered_kustomization);
    (occupied && !ours).then(|| {
        format!(
            "apps/{ns}: exists, and apps/{ns}/kustomization.yaml has no \"{RENDER_MARKER}\" line"
        )
    })
}

/// The namespace whose folder `files` (one environment's render) fills: the `<ns>` of its
/// `apps/<ns>/kustomization.yaml`.
#[must_use]
pub fn namespace_of(files: &BTreeMap<String, String>) -> Option<&str> {
    files.keys().find_map(|path| {
        let ns = path
            .strip_prefix("apps/")?
            .strip_suffix("/kustomization.yaml")?;
        (!ns.contains('/') && ns != "databases").then_some(ns)
    })
}

/// `text` on one line: every control character and line or paragraph separator becomes a space.
/// YAML (and so Kustomize) breaks a line at CR, LF, NEL, U+2028 and U+2029, so a comment that
/// quotes a manifest field must not carry one (the schema refuses them; this is the second wall).
#[must_use]
pub fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn kustomization(app: &AppManifest, env: Env, resources: &[String]) -> String {
    let hosts = served_hosts(app, env);
    let hosts = if hosts.is_empty() {
        "no hosts".to_owned()
    } else {
        format!("hosts {}", hosts.join(", "))
    };
    let mut out = format!(
        "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\n\
         # {name} ({repo}) - {env}. Namespace {ns}, {hosts}, branch {branch}{images}.\n\
         # {RENDER_MARKER} from the app manifest (Ever One spec 021): change the\n\
         # manifest and render again instead of editing these files.\n\
         resources:\n",
        name = one_line(&app.name),
        repo = one_line(&app.repo),
        ns = app.namespace(env),
        branch = env.branch(),
        images = if env == Env::Prod {
            ", images pinned by digest".to_owned()
        } else {
            format!(" -> :{env}")
        },
    );
    for resource in resources {
        out.push_str("  - ");
        out.push_str(resource);
        out.push('\n');
    }
    out
}

/// The Image Updater's annotations: each image at the environment's tag, its digest written back to
/// the deployment repository. Dev and stage only.
fn image_updater(app: &AppManifest, env: Env, repo: &Repo) -> serde_json::Map<String, Value> {
    let mut annotations = serde_json::Map::new();
    let mut list = Vec::new();
    for repository in app.images.values() {
        let alias = image_alias(repository);
        annotations.insert(
            format!("argocd-image-updater.argoproj.io/{alias}.allow-tags"),
            json!(format!("regexp:^{env}$")),
        );
        annotations.insert(
            format!("argocd-image-updater.argoproj.io/{alias}.update-strategy"),
            json!("digest"),
        );
        list.push(format!("{alias}={repository}:{env}"));
    }
    annotations.insert(
        "argocd-image-updater.argoproj.io/git-branch".to_owned(),
        json!("main"),
    );
    annotations.insert(
        "argocd-image-updater.argoproj.io/image-list".to_owned(),
        json!(list.join(",")),
    );
    annotations.insert(
        "argocd-image-updater.argoproj.io/write-back-method".to_owned(),
        json!(repo.write_back()),
    );
    annotations
}

fn application(app: &AppManifest, env: Env, repo: &Repo) -> Value {
    let ns = app.namespace(env);
    let mut metadata = json!({ "name": ns, "namespace": "argocd" });
    // Production's images are pinned in the app folder: an updater would move them by itself.
    if env != Env::Prod {
        metadata["annotations"] = Value::Object(image_updater(app, env, repo));
    }
    json!({
        "apiVersion": "argoproj.io/v1alpha1",
        "kind": "Application",
        "metadata": metadata,
        "spec": {
            "destination": { "namespace": ns, "server": "https://kubernetes.default.svc" },
            "project": "default",
            "source": {
                "path": format!("apps/{ns}"),
                "repoURL": repo.url,
                "targetRevision": "main",
            },
            "syncPolicy": {
                "automated": { "prune": false, "selfHeal": true },
                "syncOptions": ["CreateNamespace=true", "ServerSideApply=true"],
                "retry": {
                    "limit": 5,
                    "backoff": { "duration": "30s", "factor": 2, "maxDuration": "5m" },
                },
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use serde_json::Value;

    use super::super::manifest::{AppManifest, Env};
    use super::super::pins::{EXAMPLE_DIGEST, Pins};
    use super::{
        Repo, foreign_folder, is_rendered_kustomization, namespace_of, one_line, render_all,
    };

    fn repo(path: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path)
    }

    /// Acme Shop's manifest as the `apps` plugin hands it over: its schema check passed (the
    /// `apps` crate's own tests run it on this file), so the types read it as it is.
    fn acme_shop() -> AppManifest {
        let text = std::fs::read_to_string(repo("examples/apps/acme-shop.app.json"))
            .expect("examples/apps/acme-shop.app.json");
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}"))
    }

    /// One environment of `app`, production at the examples' digest.
    fn render(app: &AppManifest, env: Env, repo: &Repo) -> BTreeMap<String, String> {
        super::render(app, env, repo, &Pins::example(app)).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The files of `apps/<ns>/`, by name: what a later render reads the pins from.
    fn folder(files: &BTreeMap<String, String>, ns: &str) -> BTreeMap<String, String> {
        let dir = format!("apps/{ns}/");
        files
            .iter()
            .filter_map(|(path, text)| Some((path.strip_prefix(&dir)?.to_owned(), text.clone())))
            .collect()
    }

    fn files_under(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).expect("read the fixture").flatten() {
            let path = entry.path();
            if path.is_dir() {
                files_under(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .expect("under the root")
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = std::fs::read_to_string(&path).expect("read a fixture file");
                out.insert(rel, text.replace("\r\n", "\n"));
            }
        }
    }

    /// The committed render of Acme Shop is exactly what the renderer writes, file for file
    /// (`UPDATE_GOLDEN=1 cargo test -p ever-one-k8s-render` rewrites it).
    #[test]
    fn the_acme_shop_fixture_is_the_render() {
        let app = acme_shop();
        let want = render_all(&app, &Repo::example(), &Pins::example(&app)).expect("pinned");
        let root = repo("examples/apps/rendered/acme-shop");
        if std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1") {
            let _ = std::fs::remove_dir_all(&root);
            for (path, text) in &want {
                let target = root.join(path);
                std::fs::create_dir_all(target.parent().expect("a parent")).expect("mkdir");
                std::fs::write(&target, text).expect("write the fixture");
            }
        }
        let mut have = BTreeMap::new();
        files_under(&root, &root, &mut have);
        let stale: Vec<&String> = want
            .iter()
            .filter(|(p, t)| have.get(*p) != Some(*t))
            .map(|(p, _)| p)
            .collect();
        let extra: Vec<&String> = have.keys().filter(|p| !want.contains_key(*p)).collect();
        assert!(
            stale.is_empty() && extra.is_empty(),
            "examples/apps/rendered/acme-shop is stale (UPDATE_GOLDEN=1 cargo test -p ever-one-k8s-render): \
             differs {stale:?}, not rendered {extra:?}"
        );
    }

    fn is_json(path: &str) -> bool {
        Path::new(path)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    }

    #[test]
    fn every_rendered_json_file_parses_and_names_its_namespace() {
        let app = acme_shop();
        for env in Env::ALL {
            let files = render(&app, env, &Repo::example());
            let ns = app.namespace(env);
            for (path, text) in &files {
                if !is_json(path) {
                    continue;
                }
                let value: Value = serde_json::from_str(text).expect("JSON");
                let namespace = value["metadata"]["namespace"].as_str().unwrap_or_default();
                if path.starts_with("apps/databases/") {
                    assert_eq!(namespace, "databases", "{path}");
                } else if path.starts_with("argocd/") {
                    assert_eq!(namespace, "argocd", "{path}");
                    assert_eq!(value["spec"]["destination"]["namespace"], ns.as_str());
                } else {
                    assert_eq!(namespace, ns, "{path}");
                }
            }
            // The kustomization lists exactly the JSON resources of the folder.
            let dir = format!("apps/{ns}/");
            let kustomization = &files[&format!("{dir}kustomization.yaml")];
            for path in files.keys().filter(|p| p.starts_with(&dir) && is_json(p)) {
                let name = path.trim_start_matches(&dir);
                assert!(
                    kustomization.contains(&format!("  - {name}\n")),
                    "{name} is not listed"
                );
            }
        }
    }

    #[test]
    fn the_pods_follow_the_fleet_security_rules() {
        let app = acme_shop();
        let files = render(&app, Env::Prod, &Repo::example());
        let deploy: Value =
            serde_json::from_str(&files["apps/acme-shop-prod/deploy-server.json"]).expect("JSON");
        let pod = &deploy["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["securityContext"]["runAsUser"], 10001);
        assert_eq!(pod["securityContext"]["runAsNonRoot"], true);
        assert_eq!(
            pod["securityContext"]["seccompProfile"]["type"],
            "RuntimeDefault"
        );
        assert_eq!(pod["imagePullSecrets"][0]["name"], "ghcr-pull");
        let container = &pod["containers"][0];
        assert_eq!(
            container["image"],
            format!("ghcr.io/ever-co/shop-server:prod@{EXAMPLE_DIGEST}")
        );
        assert_eq!(
            container["securityContext"]["capabilities"]["drop"][0],
            "ALL"
        );
        assert_eq!(
            container["securityContext"]["allowPrivilegeEscalation"],
            false
        );
        assert_eq!(container["readinessProbe"]["httpGet"]["path"], "/readyz");
        assert_eq!(container["livenessProbe"]["httpGet"]["path"], "/healthz");
        assert_eq!(deploy["spec"]["replicas"], 1);
        // The ConfigMap wins over the Secret: it is the later envFrom source.
        assert!(container["envFrom"][0].get("secretRef").is_some());
        assert!(container["envFrom"][1].get("configMapRef").is_some());
        // The pods get the session pooler's URL.
        let db = container["env"]
            .as_array()
            .expect("env")
            .iter()
            .find(|e| e["name"] == "DATABASE_URL")
            .expect("DATABASE_URL is pinned");
        assert_eq!(
            db["valueFrom"]["secretKeyRef"]["key"],
            "DATABASE_URL_SESSION"
        );
    }

    #[test]
    fn a_streaming_route_gets_the_sse_annotations_and_a_planned_route_nothing() {
        let app = acme_shop();
        let files = render(&app, Env::Dev, &Repo::example());
        let live: Value =
            serde_json::from_str(&files["apps/acme-shop-dev/ing-live.json"]).expect("JSON");
        let notes = &live["metadata"]["annotations"];
        assert_eq!(notes["nginx.ingress.kubernetes.io/proxy-buffering"], "off");
        assert_eq!(
            notes["nginx.ingress.kubernetes.io/proxy-read-timeout"],
            "3600"
        );
        assert!(
            notes
                .get("nginx.ingress.kubernetes.io/proxy-body-size")
                .is_none()
        );
        assert_eq!(
            live["spec"]["rules"][0]["http"]["paths"][0]["path"],
            "/v1/live"
        );
        let admin: Value =
            serde_json::from_str(&files["apps/acme-shop-dev/ing-admin.json"]).expect("JSON");
        assert_eq!(
            admin["spec"]["rules"][0]["host"],
            "shop-admin-dev.example.com"
        );
        assert_eq!(
            admin["spec"]["rules"][0]["http"]["paths"][0]["backend"]["service"]["port"]["number"],
            8081
        );
        assert!(
            !files.keys().any(|p| p.contains("ing-mcp")),
            "planned: not rendered"
        );
        let prod = render(&app, Env::Prod, &Repo::example());
        assert!(
            !prod.keys().any(|p| p.contains("ing-mcp")),
            "planned: not rendered in prod either"
        );
    }

    /// The schema refuses a line break in `name`; the render does not rely on it. A manifest that
    /// reached the render anyway (typed by hand, an older schema) still writes one comment line.
    #[test]
    fn a_line_break_in_the_name_cannot_add_a_kustomization_key() {
        let clean = render(&acme_shop(), Env::Dev, &Repo::example());
        let clean = &clean["apps/acme-shop-dev/kustomization.yaml"];
        for name in [
            "Shop\nnamespace: argocd\nnamePrefix: x-\n#",
            "Shop\r\nnamespace: argocd",
            "Shop\u{85}namespace: argocd",
            "Shop\u{2028}namespace: argocd\u{2029}#",
        ] {
            let mut app = acme_shop();
            app.name = name.to_owned();
            let files = render(&app, Env::Dev, &Repo::example());
            let text = &files["apps/acme-shop-dev/kustomization.yaml"];
            assert_eq!(
                text.lines().count(),
                clean.lines().count(),
                "{name:?}: {text}"
            );
            for line in text.lines() {
                assert!(
                    line.starts_with('#')
                        || line.starts_with("  - ")
                        || ["apiVersion:", "kind:", "resources:"]
                            .iter()
                            .any(|k| line.starts_with(k)),
                    "{name:?} added {line:?}"
                );
                assert!(
                    !line.contains(['\u{85}', '\u{2028}', '\u{2029}', '\r']),
                    "{line:?}"
                );
            }
            assert!(is_rendered_kustomization(text));
        }
        assert_eq!(one_line("a\nb\tc\u{7f}d\u{2028}e"), "a b c d e");
        assert_eq!(one_line("Acme Shop — “live”"), "Acme Shop — “live”");
    }

    #[test]
    fn the_marker_tells_a_rendered_folder_from_a_hand_written_one() {
        let files = render(&acme_shop(), Env::Prod, &Repo::example());
        assert!(is_rendered_kustomization(
            &files["apps/acme-shop-prod/kustomization.yaml"]
        ));
        assert!(!is_rendered_kustomization(
            "apiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\nresources:\n  - deployment.yaml\n"
        ));
        // The marker counts only in a comment, not inside a resource name.
        assert!(!is_rendered_kustomization(
            "resources:\n  - Rendered by `ever-one apps render`.yaml\n"
        ));
    }

    /// One ownership rule for the CLI and a `fleet-v1` target (H07): a free environment, or one
    /// whose folder the render wrote, is the render's; an occupied one without the marker is not.
    #[test]
    fn an_occupied_folder_without_the_marker_is_refused_by_name() {
        let files = render(&acme_shop(), Env::Dev, &Repo::example());
        assert_eq!(namespace_of(&files), Some("acme-shop-dev"));
        let ours = &files["apps/acme-shop-dev/kustomization.yaml"];
        assert_eq!(
            foreign_folder("acme-shop-dev", false, None),
            None,
            "nothing there yet"
        );
        assert_eq!(
            foreign_folder("acme-shop-dev", true, Some(ours)),
            None,
            "the render's own"
        );
        let refused = foreign_folder("acme-shop-dev", true, Some("resources:\n  - a.yaml\n"))
            .expect("a hand-written folder is refused");
        assert!(
            refused.starts_with("apps/acme-shop-dev: exists"),
            "{refused}"
        );
        assert!(
            foreign_folder("acme-shop-dev", true, None).is_some(),
            "an Application alone"
        );
        assert_eq!(namespace_of(&BTreeMap::new()), None);
    }

    #[test]
    fn the_application_tracks_each_image_at_the_environment_tag() {
        let app = acme_shop();
        let files = render(&app, Env::Stage, &Repo::example());
        let application: Value =
            serde_json::from_str(&files["argocd/applications/acme-shop-stage.json"]).expect("JSON");
        let notes = &application["metadata"]["annotations"];
        assert_eq!(
            notes["argocd-image-updater.argoproj.io/image-list"],
            "shop-server=ghcr.io/ever-co/shop-server:stage"
        );
        assert_eq!(
            notes["argocd-image-updater.argoproj.io/shop-server.allow-tags"],
            "regexp:^stage$"
        );
        assert_eq!(
            notes["argocd-image-updater.argoproj.io/shop-server.update-strategy"],
            "digest"
        );
        assert_eq!(
            application["spec"]["source"]["path"],
            "apps/acme-shop-stage"
        );
        let deploy: Value =
            serde_json::from_str(&files["apps/acme-shop-stage/deploy-server.json"]).expect("JSON");
        assert_eq!(
            deploy["spec"]["template"]["spec"]["containers"][0]["image"],
            "ghcr.io/ever-co/shop-server:stage"
        );
    }

    /// Nothing moves production by itself: no file of its render carries an Image Updater
    /// annotation or an image at a tag alone. Dev and stage are the control: they have both.
    #[test]
    fn production_is_pinned_and_has_no_updater() {
        let app = acme_shop();
        for env in Env::ALL {
            let ns = app.namespace(env);
            let files = render(&app, env, &Repo::example());
            let updated = files
                .values()
                .any(|text| text.contains("argocd-image-updater.argoproj.io/"));
            assert_eq!(updated, env != Env::Prod, "{ns}: the updater's annotations");
            let application: Value =
                serde_json::from_str(&files[&format!("argocd/applications/{ns}.json")])
                    .expect("JSON");
            assert_eq!(
                application["metadata"].get("annotations").is_some(),
                env != Env::Prod
            );
            for (path, text) in files.iter().filter(|(path, _)| is_json(path)) {
                for line in text.lines().filter(|l| l.contains("\"image\": ")) {
                    assert_eq!(
                        line.contains("@sha256:"),
                        env == Env::Prod,
                        "{path}: {line}"
                    );
                }
            }
        }
        let refused = super::render(&app, Env::Prod, &Repo::example(), &Pins::default())
            .expect_err("production without a digest");
        assert!(refused.contains("acme-shop-prod"), "{refused}");
        assert!(render_all(&app, &Repo::example(), &Pins::default()).is_err());
        for env in [Env::Dev, Env::Stage] {
            assert_eq!(
                super::render(&app, env, &Repo::example(), &Pins::default()),
                Ok(render(&app, env, &Repo::example())),
                "{env} needs no digest"
            );
        }
    }

    /// Rendered again over its own folder, production keeps its digest, and so does a release
    /// made by changing only the digest in the Deployment: no other file depends on it.
    #[test]
    fn a_pinned_production_folder_renders_to_itself() {
        let app = acme_shop();
        let first = render(&app, Env::Prod, &Repo::example());
        let released = format!("sha256:{}", "e".repeat(64));
        let deploy = "apps/acme-shop-prod/deploy-server.json";
        let mut next = first.clone();
        let text = next[deploy].replace(EXAMPLE_DIGEST, &released);
        assert_ne!(text, next[deploy], "the Deployment names the digest");
        next.insert(deploy.to_owned(), text);
        for files in [first, next] {
            let pins = Pins::read(&app, &folder(&files, "acme-shop-prod"))
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(
                super::render(&app, Env::Prod, &Repo::example(), &pins),
                Ok(files)
            );
        }
    }

    /// The fleet's rendered production apps before this rule: `:prod` in the Deployment, the digest
    /// in the file the Image Updater wrote, its annotations on the Application. One render pins the
    /// Deployment at the very reference Argo CD already applies, so no pod rolls.
    #[test]
    fn an_updated_production_app_is_pinned_at_the_digest_it_runs() {
        let app = acme_shop();
        let running = format!("ghcr.io/ever-co/shop-server:prod@sha256:{}", "c".repeat(64));
        let mut before = folder(&render(&app, Env::Prod, &Repo::example()), "acme-shop-prod");
        let deploy = before["deploy-server.json"].replace(&format!("@{EXAMPLE_DIGEST}"), "");
        before.insert("deploy-server.json".to_owned(), deploy);
        before.insert(
            ".argocd-source-acme-shop-prod.yaml".to_owned(),
            format!("kustomize:\n  images:\n  - {running}\n"),
        );
        let pins = Pins::read(&app, &before).unwrap_or_else(|e| panic!("{e}"));
        let files = super::render(&app, Env::Prod, &Repo::example(), &pins)
            .unwrap_or_else(|e| panic!("{e}"));
        let deploy: Value =
            serde_json::from_str(&files["apps/acme-shop-prod/deploy-server.json"]).expect("JSON");
        assert_eq!(
            deploy["spec"]["template"]["spec"]["containers"][0]["image"],
            running
        );
        assert!(!files.keys().any(|path| path.contains(".argocd-source")));
    }
}
