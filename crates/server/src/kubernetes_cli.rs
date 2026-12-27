//! `ever-one kubernetes …` (spec 028 / H07 §5): the workspace's attached clusters and `GitOps`
//! targets, on a running platform, through `/v1/actions` as the API key's account (`ONE_URL`, `ONE_API_KEY`): the same
//! actions the routes under `/v1/kubernetes`, the assistant and MCP run.
//!
//! A kubeconfig is read from a file and sent once; nothing is written to disk. Exit codes as the
//! rest of the CLI: 0 done, 1 refused, 2 an error.

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// `ever-one kubernetes`.
#[derive(Debug, Subcommand)]
pub(crate) enum KubernetesAction {
    /// Attach a cluster with a kubeconfig (mode `token`).
    Attach {
        /// Lowercase letters, digits and hyphens; unique in the workspace.
        #[arg(long)]
        name: String,
        /// `token` (a kubeconfig); `agent` and `in-cluster` are refused in this build.
        #[arg(long, default_value = "token")]
        mode: String,
        /// The kubeconfig file (one static credential, the CA embedded).
        #[arg(long)]
        kubeconfig: Option<std::path::PathBuf>,
        /// The context to read, when the kubeconfig holds several.
        #[arg(long)]
        context: Option<String>,
        /// Only these prepared namespaces (repeat), instead of a namespace per environment.
        #[arg(long = "namespace")]
        namespaces: Vec<String>,
    },
    /// List the attached clusters.
    List {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one cluster: settings, discovery, the last validation.
    Get {
        /// The cluster's target id (`tgt_…`).
        id: String,
    },
    /// Check a cluster's version and access now.
    Validate {
        /// The cluster's target id (`tgt_…`).
        id: String,
    },
    /// Let go of a cluster: its workloads keep running, or (`--remove`) are destroyed first.
    Detach {
        /// The cluster's target id (`tgt_…`).
        id: String,
        /// Destroy every resource Ever One runs there first (needs `--export`).
        #[arg(long)]
        remove: bool,
        /// The answer to the export offer: `exported` or `declined`.
        #[arg(long)]
        export: Option<String>,
    },
    /// List objects labelled as a resource's that no apply of it wrote (reported, never deleted).
    Orphans {
        /// The cluster's target id (`tgt_…`).
        id: String,
    },
    /// Preview what a release of a resource becomes on an attached cluster (nothing is written).
    Render {
        /// The resource (`res_…`).
        resource: String,
        /// A release of it (`rel_…`); default: the one it runs now.
        #[arg(long)]
        release: Option<String>,
        /// The cluster's target id (`tgt_…`); default: the one the resource is placed on.
        #[arg(long)]
        cluster: Option<String>,
        /// Write one JSON file per object into this directory instead of printing them.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Print the RBAC YAML that gives Ever One the access it checks for.
    Rbac {
        /// `cluster` (Ever One creates namespaces) or `namespaces` (prepared ones only).
        #[arg(long, default_value = "cluster")]
        scope: String,
    },
    /// Replace a cluster's credential (same API server) or change its settings.
    Update {
        /// The cluster's target id (`tgt_…`).
        id: String,
        /// A new kubeconfig file for the same API server.
        #[arg(long)]
        kubeconfig: Option<std::path::PathBuf>,
        /// The context to read.
        #[arg(long)]
        context: Option<String>,
        /// `gateway`, `ingress` or `none`.
        #[arg(long)]
        route_api: Option<String>,
        /// `<namespace>/<name>` of the Gateway routes attach to (Gateway API).
        #[arg(long)]
        gateway: Option<String>,
        /// The ingress class routes use.
        #[arg(long)]
        ingress_class: Option<String>,
        /// The cert-manager cluster issuer certificates come from.
        #[arg(long)]
        cluster_issuer: Option<String>,
        /// `cert-manager`, `upstream-terminated` or `custom-only`.
        #[arg(long)]
        tls_mode: Option<String>,
        /// A namespace the route controller runs in (repeat for several; replaces the list).
        #[arg(long = "ingress-namespace")]
        ingress_namespaces: Vec<String>,
    },
    /// `GitOps` targets: a repository a controller applies; releases arrive as change requests.
    Gitops {
        #[command(subcommand)]
        action: GitopsAction,
    },
}

/// `ever-one kubernetes gitops`.
#[derive(Debug, Subcommand)]
pub(crate) enum GitopsAction {
    /// Register a repository as a target (nothing is written to it until a release).
    Attach {
        /// Lowercase letters, digits and hyphens; unique in the workspace.
        #[arg(long)]
        name: String,
        /// The workspace's Git connection that writes to the repository.
        #[arg(long)]
        connection: String,
        /// The connection's host (`github.com`, a GitLab host, …).
        #[arg(long)]
        host: String,
        /// `owner/name`.
        #[arg(long)]
        repository: String,
        /// The branch the controller applies (default `main`).
        #[arg(long)]
        branch: Option<String>,
        /// A folder of the repository, relative to its root.
        #[arg(long)]
        path: Option<String>,
        /// `flat` or `fleet-v1`.
        #[arg(long)]
        layout: Option<String>,
        /// `argocd`, `flux` or `none` (who applies the repository; informational).
        #[arg(long)]
        controller: Option<String>,
        /// Merge each change request once it is opened (the target's policy).
        #[arg(long)]
        auto_merge: bool,
        /// An attached cluster (`tgt_…`) the controller applies to, read to report state.
        #[arg(long)]
        observer: Option<String>,
        /// A platform target (staff with the `compute` scope), offered to workspaces; the
        /// connection stays this workspace's.
        #[arg(long)]
        platform: bool,
    },
    /// List the `GitOps` targets.
    List {
        /// The platform's targets instead of the workspace's (staff with the `compute` scope).
        #[arg(long)]
        platform: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one `GitOps` target.
    Get {
        /// The target's id (`tgt_…`).
        id: String,
    },
    /// Change a `GitOps` target's controller, auto-merge or observer (the repository, branch,
    /// path and layout stay).
    Update {
        /// The target's id (`tgt_…`).
        id: String,
        /// `argocd`, `flux` or `none`.
        #[arg(long)]
        controller: Option<String>,
        /// Merge each change request once it is opened: `true` or `false`.
        #[arg(long)]
        auto_merge: Option<bool>,
        /// An attached cluster (`tgt_…`) the controller applies to, read to report state.
        #[arg(long, conflicts_with = "no_observer")]
        observer: Option<String>,
        /// Stop observing a cluster.
        #[arg(long)]
        no_observer: bool,
    },
    /// Forget a `GitOps` target (the repository is left as it is).
    Remove {
        /// The target's id (`tgt_…`).
        id: String,
    },
}

/// What a subcommand prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// The clusters as a table.
    Table,
    /// The `GitOps` targets as a table.
    Targets,
    /// The JSON as it is.
    Json,
    /// The `yaml` field as text.
    Yaml,
    /// The rendered objects, one file each, into the `--out` directory.
    Files,
}

fn read_kubeconfig(path: &std::path::Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

/// The action a subcommand runs: `(name, input, shape)`.
fn call(action: KubernetesAction) -> anyhow::Result<(&'static str, Value, Shape)> {
    Ok(match action {
        KubernetesAction::Attach {
            name,
            mode,
            kubeconfig,
            context,
            namespaces,
        } => {
            let mut input = Map::new();
            input.insert("name".into(), Value::String(name));
            input.insert("mode".into(), Value::String(mode));
            if let Some(path) = kubeconfig {
                input.insert("kubeconfig".into(), Value::String(read_kubeconfig(&path)?));
            }
            if let Some(context) = context {
                input.insert("context".into(), Value::String(context));
            }
            if !namespaces.is_empty() {
                input.insert("namespace_scope".into(), json!("precreated"));
                input.insert("namespaces".into(), json!(namespaces));
            }
            ("kubernetes.attach", Value::Object(input), Shape::Json)
        }
        KubernetesAction::List { json } => (
            "kubernetes.clusters",
            json!({}),
            if json { Shape::Json } else { Shape::Table },
        ),
        KubernetesAction::Get { id } => {
            ("kubernetes.cluster", json!({ "cluster": id }), Shape::Json)
        }
        KubernetesAction::Validate { id } => {
            ("kubernetes.validate", json!({ "cluster": id }), Shape::Json)
        }
        KubernetesAction::Detach { id, remove, export } => {
            let mut input = Map::new();
            input.insert("cluster".into(), Value::String(id));
            input.insert(
                "mode".into(),
                json!(if remove { "remove" } else { "leave" }),
            );
            if let Some(export) = export {
                input.insert("export".into(), Value::String(export));
            }
            ("kubernetes.detach", Value::Object(input), Shape::Json)
        }
        KubernetesAction::Orphans { id } => {
            ("kubernetes.orphans", json!({ "cluster": id }), Shape::Json)
        }
        KubernetesAction::Render {
            resource,
            release,
            cluster,
            out,
        } => render(resource, release, cluster, out.is_some()),
        KubernetesAction::Rbac { scope } => {
            ("kubernetes.rbac", json!({ "scope": scope }), Shape::Yaml)
        }
        KubernetesAction::Update {
            id,
            kubeconfig,
            context,
            route_api,
            gateway,
            ingress_class,
            cluster_issuer,
            tls_mode,
            ingress_namespaces,
        } => {
            let mut input = Map::new();
            input.insert("cluster".into(), Value::String(id));
            if let Some(path) = kubeconfig {
                input.insert("kubeconfig".into(), Value::String(read_kubeconfig(&path)?));
            }
            for (key, value) in [
                ("context", context),
                ("route_api", route_api),
                ("gateway_ref", gateway),
                ("ingress_class", ingress_class),
                ("cluster_issuer", cluster_issuer),
                ("tls_mode", tls_mode),
            ] {
                if let Some(value) = value {
                    input.insert(key.into(), Value::String(value));
                }
            }
            if !ingress_namespaces.is_empty() {
                input.insert("ingress_namespaces".into(), json!(ingress_namespaces));
            }
            ("kubernetes.update", Value::Object(input), Shape::Json)
        }
        KubernetesAction::Gitops { action } => gitops(action),
    })
}

/// The action `render` runs: only the options given; files when `--out` names a directory.
fn render(
    resource: String,
    release: Option<String>,
    cluster: Option<String>,
    files: bool,
) -> (&'static str, Value, Shape) {
    let mut input = Map::new();
    input.insert("resource".into(), Value::String(resource));
    for (key, value) in [("release", release), ("cluster", cluster)] {
        if let Some(value) = value {
            input.insert(key.into(), Value::String(value));
        }
    }
    let shape = if files { Shape::Files } else { Shape::Json };
    ("kubernetes.render", Value::Object(input), shape)
}

/// The action a `gitops` subcommand runs.
fn gitops(action: GitopsAction) -> (&'static str, Value, Shape) {
    match action {
        GitopsAction::Attach {
            name,
            connection,
            host,
            repository,
            branch,
            path,
            layout,
            controller,
            auto_merge,
            observer,
            platform,
        } => {
            let mut input = Map::new();
            for (key, value) in [
                ("name", name),
                ("connection", connection),
                ("host", host),
                ("repository", repository),
            ] {
                input.insert(key.into(), Value::String(value));
            }
            for (key, value) in [
                ("branch", branch),
                ("path", path),
                ("layout", layout),
                ("controller", controller),
                ("observer", observer),
            ] {
                if let Some(value) = value {
                    input.insert(key.into(), Value::String(value));
                }
            }
            if auto_merge {
                input.insert("auto_merge".into(), Value::Bool(true));
            }
            if platform {
                input.insert("scope".into(), Value::String("platform".into()));
            }
            (
                "kubernetes.gitops_attach",
                Value::Object(input),
                Shape::Json,
            )
        }
        GitopsAction::List { platform, json } => (
            "kubernetes.gitops_targets",
            if platform {
                json!({ "scope": "platform" })
            } else {
                json!({})
            },
            if json { Shape::Json } else { Shape::Targets },
        ),
        GitopsAction::Get { id } => (
            "kubernetes.gitops_target",
            json!({ "target": id }),
            Shape::Json,
        ),
        GitopsAction::Update {
            id,
            controller,
            auto_merge,
            observer,
            no_observer,
        } => {
            let mut input = Map::new();
            input.insert("target".into(), Value::String(id));
            if let Some(controller) = controller {
                input.insert("controller".into(), Value::String(controller));
            }
            if let Some(auto_merge) = auto_merge {
                input.insert("auto_merge".into(), Value::Bool(auto_merge));
            }
            if no_observer {
                input.insert("observer".into(), Value::String(String::new()));
            } else if let Some(observer) = observer {
                input.insert("observer".into(), Value::String(observer));
            }
            (
                "kubernetes.gitops_update",
                Value::Object(input),
                Shape::Json,
            )
        }
        GitopsAction::Remove { id } => (
            "kubernetes.gitops_remove",
            json!({ "target": id }),
            Shape::Json,
        ),
    }
}

/// A field as table text.
fn cell(row: &Value, key: &str) -> String {
    match &row[key] {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => "-".to_owned(),
    }
}

/// The `GitOps` targets as a table: one per line.
fn targets(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<9} {:<10} {:<5} NAME / REPOSITORY",
        "ID", "LAYOUT", "CONTROLLER", "AUTO"
    )];
    for t in body["targets"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{:<31} {:<9} {:<10} {:<5} {} {}:{}",
            cell(t, "id"),
            cell(t, "layout"),
            cell(t, "controller"),
            if t["auto_merge"] == true { "yes" } else { "no" },
            cell(t, "name"),
            cell(t, "repository"),
            cell(t, "branch"),
        ));
    }
    lines.join(
        "
",
    )
}

/// The list as a table: one cluster per line.
fn table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<10} {:<9} {:<9} {:<6} NAME",
        "ID", "STATE", "MODE", "VERSION", "NODES"
    )];
    for c in body["clusters"].as_array().into_iter().flatten() {
        let text = |key: &str| cell(c, key);
        lines.push(format!(
            "{:<31} {:<10} {:<9} {:<9} {:<6} {}",
            text("id"),
            text("state"),
            text("mode"),
            text("version"),
            text("nodes_ready"),
            text("name")
        ));
    }
    lines.join("\n")
}

/// A file name for each rendered object, in render order: `NN-<kind>-<name>.json`.
fn object_files(body: &Value) -> Vec<(String, String)> {
    body["objects"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, object)| {
            let part = |v: &Value| {
                v.as_str()
                    .unwrap_or("object")
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect::<String>()
            };
            (
                format!(
                    "{:02}-{}-{}.json",
                    i + 1,
                    part(&object["kind"]),
                    part(&object["metadata"]["name"])
                ),
                serde_json::to_string_pretty(object).unwrap_or_default(),
            )
        })
        .collect()
}

/// Writes the rendered objects into `dir` (made when absent); what to print.
fn write_files(dir: &std::path::Path, body: &Value) -> anyhow::Result<String> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut lines = vec![format!(
        "namespace {}",
        body["namespace"].as_str().unwrap_or("-")
    )];
    for (name, text) in object_files(body) {
        let path = dir.join(&name);
        std::fs::write(&path, format!("{text}\n"))
            .with_context(|| format!("write {}", path.display()))?;
        lines.push(path.display().to_string());
    }
    Ok(lines.join("\n"))
}

/// `ever-one kubernetes …`; the exit code.
pub(crate) async fn kubernetes(action: KubernetesAction) -> i32 {
    let out = match &action {
        KubernetesAction::Render { out, .. } => out.clone(),
        _ => None,
    };
    let outcome = async {
        let (name, input, shape) = call(action)?;
        let (ok, body) = invoke(name, &input).await?;
        anyhow::Ok((ok, body, shape))
    }
    .await;
    match outcome {
        Ok((true, body, shape)) => {
            let text = match (shape, &out) {
                (Shape::Table, _) => table(&body),
                (Shape::Targets, _) => targets(&body),
                (Shape::Yaml, _) => body["yaml"].as_str().unwrap_or_default().to_owned(),
                (Shape::Files, Some(dir)) => match write_files(dir, &body) {
                    Ok(text) => text,
                    Err(error) => {
                        let _ = writeln!(std::io::stderr(), "error: {error:#}");
                        return EXIT_ERROR;
                    }
                },
                (Shape::Json | Shape::Files, _) => {
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                }
            };
            let _ = writeln!(std::io::stdout(), "{text}");
            EXIT_OK
        }
        Ok((false, body, _)) => {
            let detail = body["detail"]
                .as_str()
                .map_or_else(|| body.to_string(), str::to_owned);
            let _ = writeln!(std::io::stderr(), "refused: {detail}");
            EXIT_REFUSED
        }
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "error: {error:#}");
            EXIT_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{GitopsAction, KubernetesAction, Shape, call, object_files, table, targets};

    /// `render` maps to `kubernetes.render` with only the options given; `--out` writes one file
    /// per object, named in render order by kind and name (characters a file name should not hold
    /// become `-`).
    #[test]
    fn render_maps_to_the_preview_and_names_one_file_per_object() {
        let (name, input, shape) = call(KubernetesAction::Render {
            resource: "res_1".into(),
            release: Some("rel_1".into()),
            cluster: None,
            out: Some("manifests".into()),
        })
        .unwrap();
        assert_eq!(
            (name, input, shape),
            (
                "kubernetes.render",
                json!({ "resource": "res_1", "release": "rel_1" }),
                Shape::Files
            )
        );
        let (_, _, shape) = call(KubernetesAction::Render {
            resource: "res_1".into(),
            release: None,
            cluster: Some("tgt_1".into()),
            out: None,
        })
        .unwrap();
        assert_eq!(shape, Shape::Json);
        let files = object_files(&json!({ "objects": [
            { "kind": "Deployment", "metadata": { "name": "shop-web" } },
            { "kind": "Service", "metadata": { "name": "../etc" } },
        ] }));
        assert_eq!(
            files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["01-deployment-shop-web.json", "02-service----etc.json"]
        );
        assert!(files[0].1.contains("\"kind\": \"Deployment\""));
    }

    #[test]
    fn subcommands_map_to_actions() {
        let dir = std::env::temp_dir().join(format!("ever-one-kcli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("kubeconfig");
        std::fs::write(&file, "apiVersion: v1\nkind: Config\n").unwrap();
        let (name, input, shape) = call(KubernetesAction::Attach {
            name: "lab".into(),
            mode: "token".into(),
            kubeconfig: Some(file.clone()),
            context: Some("lab".into()),
            namespaces: vec!["shop-prod".into()],
        })
        .unwrap();
        assert_eq!(name, "kubernetes.attach");
        assert_eq!(shape, Shape::Json);
        assert_eq!(
            input,
            json!({ "name": "lab", "mode": "token", "kubeconfig": "apiVersion: v1\nkind: Config\n",
                    "context": "lab", "namespace_scope": "precreated", "namespaces": ["shop-prod"] })
        );
        let (name, input, shape) = call(KubernetesAction::Rbac {
            scope: "namespaces".into(),
        })
        .unwrap();
        assert_eq!(
            (name, input, shape),
            (
                "kubernetes.rbac",
                json!({ "scope": "namespaces" }),
                Shape::Yaml
            )
        );
        let (name, _, shape) = call(KubernetesAction::List { json: false }).unwrap();
        assert_eq!((name, shape), ("kubernetes.clusters", Shape::Table));
        let missing = call(KubernetesAction::Update {
            id: "tgt_x".into(),
            kubeconfig: Some(dir.join("absent")),
            context: None,
            route_api: None,
            gateway: None,
            ingress_class: None,
            cluster_issuer: None,
            tls_mode: None,
            ingress_namespaces: Vec::new(),
        });
        assert!(
            missing.is_err(),
            "an unreadable kubeconfig fails before anything is sent"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitops_subcommands_map_to_actions() {
        let (name, input, shape) = call(KubernetesAction::Gitops {
            action: GitopsAction::Attach {
                name: "apps".into(),
                connection: "github".into(),
                host: "github.com".into(),
                repository: "acme/deploy".into(),
                branch: None,
                path: Some("clusters/prod".into()),
                layout: Some("flat".into()),
                controller: None,
                auto_merge: true,
                observer: None,
                platform: false,
            },
        })
        .unwrap();
        assert_eq!((name, shape), ("kubernetes.gitops_attach", Shape::Json));
        assert_eq!(
            input,
            json!({ "name": "apps", "connection": "github", "host": "github.com",
                    "repository": "acme/deploy", "path": "clusters/prod", "layout": "flat",
                    "auto_merge": true })
        );
        let (name, input, _) = call(KubernetesAction::Gitops {
            action: GitopsAction::Update {
                id: "tgt_g".into(),
                controller: Some("flux".into()),
                auto_merge: Some(false),
                observer: None,
                no_observer: true,
            },
        })
        .unwrap();
        assert_eq!(
            (name, input),
            (
                "kubernetes.gitops_update",
                json!({ "target": "tgt_g", "controller": "flux", "auto_merge": false, "observer": "" })
            )
        );
        let (name, input, _) = call(KubernetesAction::Gitops {
            action: GitopsAction::Remove { id: "tgt_g".into() },
        })
        .unwrap();
        assert_eq!(
            (name, input),
            ("kubernetes.gitops_remove", json!({ "target": "tgt_g" }))
        );
        let (_, _, shape) = call(KubernetesAction::Gitops {
            action: GitopsAction::List {
                platform: false,
                json: false,
            },
        })
        .unwrap();
        assert_eq!(shape, Shape::Targets);
        // Staff's platform targets (spec 028 decision 30).
        let (_, input, _) = call(KubernetesAction::Gitops {
            action: GitopsAction::List {
                platform: true,
                json: true,
            },
        })
        .unwrap();
        assert_eq!(input, json!({ "scope": "platform" }));
        let (_, input, _) = call(KubernetesAction::Gitops {
            action: GitopsAction::Attach {
                name: "fleet".into(),
                connection: "con_x".into(),
                host: "github.com".into(),
                repository: "acme/fleet".into(),
                branch: None,
                path: None,
                layout: Some("fleet-v1".into()),
                controller: None,
                auto_merge: false,
                observer: None,
                platform: true,
            },
        })
        .unwrap();
        assert_eq!(input["scope"], "platform");
        let text = targets(&json!({ "targets": [
            { "id": "tgt_g", "name": "apps", "repository": "acme/deploy", "branch": "main",
              "layout": "fleet-v1", "controller": "argocd", "auto_merge": false }
        ] }));
        assert!(
            text.lines()
                .nth(1)
                .unwrap()
                .ends_with("apps acme/deploy:main"),
            "{text}"
        );
    }

    /// Every action of the plugin has a subcommand (the CLI is one of the surfaces, H07 §5).
    #[cfg(feature = "plugin-kubernetes")]
    #[test]
    fn every_kubernetes_action_has_a_subcommand() {
        use ever_one_http_api::HttpSurface as _;
        let gitops = |action| KubernetesAction::Gitops { action };
        let id = || "tgt_x".to_owned();
        let covered: Vec<&str> = [
            KubernetesAction::Attach {
                name: "lab".into(),
                mode: "token".into(),
                kubeconfig: None,
                context: None,
                namespaces: Vec::new(),
            },
            KubernetesAction::List { json: true },
            KubernetesAction::Get { id: id() },
            KubernetesAction::Validate { id: id() },
            KubernetesAction::Detach {
                id: id(),
                remove: false,
                export: None,
            },
            KubernetesAction::Orphans { id: id() },
            KubernetesAction::Render {
                resource: "res_x".into(),
                release: None,
                cluster: None,
                out: None,
            },
            KubernetesAction::Rbac {
                scope: "cluster".into(),
            },
            KubernetesAction::Update {
                id: id(),
                kubeconfig: None,
                context: None,
                route_api: None,
                gateway: None,
                ingress_class: None,
                cluster_issuer: None,
                tls_mode: None,
                ingress_namespaces: Vec::new(),
            },
            gitops(GitopsAction::Attach {
                name: "apps".into(),
                connection: "github".into(),
                host: "github.com".into(),
                repository: "acme/deploy".into(),
                branch: None,
                path: None,
                layout: None,
                controller: None,
                auto_merge: false,
                observer: None,
                platform: false,
            }),
            gitops(GitopsAction::List {
                platform: false,
                json: true,
            }),
            gitops(GitopsAction::Get { id: id() }),
            gitops(GitopsAction::Update {
                id: id(),
                controller: None,
                auto_merge: Some(true),
                observer: None,
                no_observer: true,
            }),
            gitops(GitopsAction::Remove { id: id() }),
        ]
        .into_iter()
        .map(|a| call(a).unwrap().0)
        .collect();
        let doc = ever_one_plugin_kubernetes::KubernetesPlugin::new()
            .openapi()
            .expect("the plugin describes its routes");
        let doc = serde_json::to_value(doc).unwrap();
        let mut actions: Vec<&str> = doc["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|ops| ops.as_object().unwrap().values())
            .filter_map(|op| op["operationId"].as_str())
            .collect();
        actions.sort_unstable();
        assert!(actions.len() >= 12, "{actions:?}");
        for action in actions {
            assert!(covered.contains(&action), "`{action}` has no subcommand");
        }
    }

    #[test]
    fn the_list_is_a_table() {
        let text = table(&json!({ "clusters": [
            { "id": "tgt_1", "state": "active", "mode": "token", "version": "1.36.4", "nodes_ready": 3, "name": "lab" }
        ] }));
        assert!(text.lines().nth(1).unwrap().contains("1.36.4"), "{text}");
        assert!(text.lines().nth(1).unwrap().ends_with("lab"));
    }
}
