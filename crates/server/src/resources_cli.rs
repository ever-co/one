//! `ever-one env …` and `ever-one resources …` (spec 022 / H01 §5): the resource model's actions
//! on a running platform, through `/v1/actions` as the API key's account (`ONE_URL`,
//! `ONE_API_KEY`) — the same registry the console, the assistant and MCP use.
//!
//! Output is a short table (lists) or the object's JSON; `--json` prints the action's JSON as it
//! is. Exit codes as the rest of the CLI: 0 done, 1 refused (the platform said no), 2 an error
//! (no platform, a bad argument).

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Map, Value, json};

/// Done.
pub(crate) const EXIT_OK: i32 = 0;
/// The platform refused.
pub(crate) const EXIT_REFUSED: i32 = 1;
/// Could not ask.
pub(crate) const EXIT_ERROR: i32 = 2;

/// `ever-one env`.
#[derive(Debug, Subcommand)]
pub(crate) enum EnvAction {
    /// List a project's environments (built-ins and custom ones).
    List {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a custom environment (on a Zero project it is committed to `ever.yml` first).
    Create {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// `[a-z][a-z0-9-]{0,30}`, not a built-in name.
        name: String,
        /// Protect it.
        #[arg(long)]
        protected: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete a custom environment that holds no resources.
    Delete {
        /// The environment's id (`env_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ever-one resources`.
#[derive(Debug, Subcommand)]
pub(crate) enum ResourcesAction {
    /// List a project's resources.
    List {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// An environment's name.
        #[arg(long)]
        env: Option<String>,
        /// A kind.
        #[arg(long)]
        kind: Option<String>,
        /// A label selector (`team=web,tier`).
        #[arg(long)]
        labels: Option<String>,
        /// Deleted resources in their grace period instead.
        #[arg(long)]
        deleted: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show a resource.
    Get {
        /// The resource's id (`res_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a resource.
    Create {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// The environment's name.
        #[arg(long)]
        env: String,
        /// The kind (`ever-one resources kinds`).
        #[arg(long)]
        kind: String,
        /// `[a-z][a-z0-9-]{0,40}`.
        name: String,
        /// The kind's spec: JSON, or `@file`.
        #[arg(long)]
        spec: Option<String>,
        /// The placement: JSON, or `@file`.
        #[arg(long)]
        placement: Option<String>,
        /// A label `key=value` (repeatable).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change a resource's spec, labels or `prevent_destroy`.
    Update {
        /// The resource's id.
        id: String,
        /// The new spec: JSON, or `@file`.
        #[arg(long)]
        spec: Option<String>,
        /// The labels `key=value` (repeatable; replaces the person-set labels).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Set or clear `prevent_destroy` (`true`/`false`).
        #[arg(long)]
        prevent_destroy: Option<bool>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change where a resource runs.
    Move {
        /// The resource's id.
        id: String,
        /// The placement: JSON, `@file`, or `none`.
        #[arg(long)]
        placement: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Copy a resource's definition to another environment or project (no secret values, no
    /// data unless `--data`, which asks the kind's owner to copy it).
    Clone {
        /// The resource's id.
        id: String,
        /// The target environment's name.
        #[arg(long)]
        to_env: Option<String>,
        /// The target project's slug.
        #[arg(long)]
        to_project: Option<String>,
        /// The clone's name.
        #[arg(long)]
        name: Option<String>,
        /// Also copy the data.
        #[arg(long)]
        data: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete a resource (restorable for 7 days).
    Delete {
        /// The resource's id.
        id: String,
        /// Confirm destroying a data-bearing resource without an export.
        #[arg(long)]
        no_export: bool,
        /// The resource's name, typed again: needed with `--no-export` for a kind that holds
        /// data (asked for at a terminal when it is left out).
        #[arg(long)]
        confirm: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Bring a deleted resource back.
    Restore {
        /// The resource's id.
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Dry run: what rolling the resource out would change on its target. Changes nothing.
    Plan {
        /// The resource's id.
        id: String,
        /// Plan the rollout of this existing release (`rel_…`) instead of the spec as it stands.
        #[arg(long)]
        release: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Roll the resource out to the target it is placed on (a running rollout is never
    /// interrupted: this one queues behind it).
    Rollout {
        /// The resource's id.
        id: String,
        /// An existing release (`rel_…`) to roll out instead of cutting one from the spec.
        #[arg(long)]
        release: Option<String>,
        /// How long to wait for readiness, in seconds (10 to 3600; 600 by default).
        #[arg(long)]
        timeout_seconds: Option<u64>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Import a manifest (`ever-app.json`) as the project's resources (idempotent by name).
    Import {
        /// The manifest file (ever-app.json, or a Compose file).
        file: std::path::PathBuf,
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// The environment, for a file that names none (a Compose file; `production` otherwise).
        #[arg(long)]
        env: Option<String>,
        /// Print what would change; write nothing.
        #[arg(long)]
        plan: bool,
        /// Also delete the manifest's resources the file no longer declares (needs `--yes`).
        #[arg(long)]
        prune: bool,
        /// Confirms `--prune`.
        #[arg(long)]
        yes: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write the manifest the project's resources describe (schema version 2), as JSON.
    Export {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// One environment only.
        #[arg(long)]
        env: Option<String>,
        /// Which imported manifest, when there are several.
        #[arg(long)]
        manifest: Option<String>,
    },
    /// The kinds this platform holds.
    Kinds {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ever-one releases`.
#[derive(Debug, Subcommand)]
pub(crate) enum ReleasesAction {
    /// A resource's releases, newest first.
    List {
        /// The resource's id (`res_…`).
        resource: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// One release.
    Get {
        /// The release's id (`rel_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// What changed between two releases (spec 031): images, variables (secrets only as
    /// changed), ports, routes, sizing, replicas, probes, commands and files.
    Diff {
        /// The release compared from (`rel_…`).
        release: String,
        /// The release compared to (`rel_…`).
        to: String,
    },
}

/// What to print a result as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Environments,
    Resources,
    Kinds,
    Releases,
    Plan,
    One,
}

/// A JSON argument: inline, or `@path` read from a file.
/// The resource's name, typed again at a terminal (`--no-export` without `--confirm`); `None`
/// with no terminal to ask on, or nothing typed (the server then answers
/// `confirm_name_required` for a kind that holds data).
fn typed_name(id: &str) -> Option<String> {
    use std::io::{BufRead as _, IsTerminal as _};
    if !std::io::stdin().is_terminal() {
        return None;
    }
    let mut ask = std::io::stderr();
    let _ = write!(
        ask,
        "Destroying {id} without an export: type its name to confirm: "
    );
    let _ = ask.flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).ok()?;
    let line = line.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

fn json_arg(text: &str) -> anyhow::Result<Value> {
    let body = match text.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).with_context(|| format!("read {path}"))?,
        None => text.to_owned(),
    };
    serde_json::from_str(&body).context("not JSON")
}

fn labels_arg(labels: &[String]) -> anyhow::Result<Value> {
    let mut map = Map::new();
    for label in labels {
        let (k, v) = label
            .split_once('=')
            .with_context(|| format!("`{label}` is not key=value"))?;
        map.insert(k.to_owned(), Value::from(v));
    }
    Ok(Value::Object(map))
}

/// Inserts `value` under `key` when present.
fn put(input: &mut Value, key: &str, value: Option<Value>) {
    if let (Value::Object(map), Some(v)) = (input, value) {
        map.insert(key.to_owned(), v);
    }
}

fn env_call(action: EnvAction) -> (&'static str, Value, Shape, bool) {
    match action {
        EnvAction::List { project, json } => (
            "resources.environments.list",
            json!({ "project": project }),
            Shape::Environments,
            json,
        ),
        EnvAction::Create {
            project,
            name,
            protected,
            json,
        } => (
            "resources.environments.create",
            json!({ "project": project, "name": name, "protected": protected }),
            Shape::One,
            json,
        ),
        EnvAction::Delete { id, json } => (
            "resources.environments.delete",
            json!({ "environment": id }),
            Shape::One,
            json,
        ),
    }
}

#[allow(clippy::too_many_lines, reason = "one arm per subcommand")]
fn resources_call(action: ResourcesAction) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        ResourcesAction::List {
            project,
            env,
            kind,
            labels,
            deleted,
            json,
        } => {
            let mut input = json!({ "project": project, "deleted": deleted });
            put(&mut input, "environment", env.map(Value::from));
            put(&mut input, "kind", kind.map(Value::from));
            put(&mut input, "labels", labels.map(Value::from));
            ("resources.list", input, Shape::Resources, json)
        }
        ResourcesAction::Get { id, json } => {
            ("resources.get", json!({ "resource": id }), Shape::One, json)
        }
        ResourcesAction::Create {
            project,
            env,
            kind,
            name,
            spec,
            placement,
            labels,
            json,
        } => {
            let mut input =
                json!({ "project": project, "environment": env, "kind": kind, "name": name });
            put(
                &mut input,
                "spec",
                spec.as_deref().map(json_arg).transpose()?,
            );
            put(
                &mut input,
                "placement",
                placement.as_deref().map(json_arg).transpose()?,
            );
            if !labels.is_empty() {
                put(&mut input, "labels", Some(labels_arg(&labels)?));
            }
            ("resources.create", input, Shape::One, json)
        }
        ResourcesAction::Update {
            id,
            spec,
            labels,
            prevent_destroy,
            json,
        } => {
            let mut input = json!({ "resource": id });
            put(
                &mut input,
                "spec",
                spec.as_deref().map(json_arg).transpose()?,
            );
            if !labels.is_empty() {
                put(&mut input, "labels", Some(labels_arg(&labels)?));
            }
            put(
                &mut input,
                "prevent_destroy",
                prevent_destroy.map(Value::from),
            );
            ("resources.update", input, Shape::One, json)
        }
        ResourcesAction::Move {
            id,
            placement,
            json,
        } => {
            let placement = if placement == "none" {
                Value::Null
            } else {
                json_arg(&placement)?
            };
            (
                "resources.move",
                json!({ "resource": id, "placement": placement }),
                Shape::One,
                json,
            )
        }
        ResourcesAction::Clone {
            id,
            to_env,
            to_project,
            name,
            data,
            json,
        } => {
            let mut input = json!({ "resource": id, "data": data });
            put(&mut input, "to_environment", to_env.map(Value::from));
            put(&mut input, "to_project", to_project.map(Value::from));
            put(&mut input, "name", name.map(Value::from));
            ("resources.clone", input, Shape::One, json)
        }
        ResourcesAction::Delete {
            id,
            no_export,
            confirm,
            json,
        } => {
            let mut input = json!({ "resource": id, "no_export": no_export });
            let confirm = if no_export {
                confirm.or_else(|| typed_name(&id))
            } else {
                confirm
            };
            put(&mut input, "confirm", confirm.map(Value::from));
            ("resources.delete", input, Shape::One, json)
        }
        ResourcesAction::Restore { id, json } => (
            "resources.restore",
            json!({ "resource": id }),
            Shape::One,
            json,
        ),
        ResourcesAction::Plan { id, release, json } => {
            let mut input = json!({ "resource": id });
            put(&mut input, "release", release.map(Value::from));
            ("resources.plan", input, Shape::One, json)
        }
        ResourcesAction::Rollout {
            id,
            release,
            timeout_seconds,
            json,
        } => {
            let mut input = json!({ "resource": id });
            put(&mut input, "release", release.map(Value::from));
            put(
                &mut input,
                "timeout_seconds",
                timeout_seconds.map(Value::from),
            );
            ("deployments.rollouts.start", input, Shape::One, json)
        }
        ResourcesAction::Kinds { json } => ("resources.kinds", json!({}), Shape::Kinds, json),
        ResourcesAction::Import {
            file,
            project,
            env,
            plan,
            prune,
            yes,
            json,
        } => {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("read {}", file.display()))?;
            // A JSON manifest goes as a document; anything else (a Compose file) as its text, for
            // the installed formats to read.
            let manifest: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
            let mut input = json!({ "project": project, "manifest": manifest, "plan": plan,
                                    "prune": prune, "confirm": yes });
            put(&mut input, "environment", env.map(Value::from));
            ("resources.import", input, Shape::Plan, json)
        }
        ResourcesAction::Export {
            project,
            env,
            manifest,
        } => {
            let mut input = json!({ "project": project });
            put(&mut input, "environment", env.map(Value::from));
            put(&mut input, "manifest", manifest.map(Value::from));
            ("resources.export", input, Shape::One, true)
        }
    })
}

/// The table a list prints as.
fn render(shape: Shape, body: &Value) -> String {
    let rows = body.as_array().cloned().unwrap_or_default();
    let cell = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    };
    let lines: Vec<String> = match shape {
        Shape::One => {
            return serde_json::to_string_pretty(body).unwrap_or_default();
        }
        Shape::Environments => rows
            .iter()
            .map(|e| {
                format!(
                    "{:<24} {:<12} {:<10} {}",
                    cell(&e["name"]),
                    cell(&e["kind"]),
                    if e["protected"] == true {
                        "protected"
                    } else {
                        "-"
                    },
                    cell(&e["id"])
                )
            })
            .collect(),
        Shape::Resources => rows
            .iter()
            .map(|r| {
                format!(
                    "{:<32} {:<12} {:<16} gen {}/{} {}",
                    format!("{}/{}", cell(&r["environment"]), cell(&r["name"])),
                    cell(&r["kind"]),
                    cell(&r["status"]["phase"]),
                    cell(&r["observed_generation"]),
                    cell(&r["generation"]),
                    cell(&r["id"])
                )
            })
            .collect(),
        Shape::Releases => rows
            .iter()
            .map(|r| {
                format!(
                    "{:<30} {:<26} {:<8} {}{}",
                    cell(&r["id"]),
                    cell(&r["created_at"]),
                    cell(&r["reason"]),
                    cell(&r["workload_hash"])
                        .chars()
                        .take(19)
                        .collect::<String>(),
                    if r["current"] == true {
                        "  (current)"
                    } else {
                        ""
                    }
                )
            })
            .collect(),
        Shape::Plan => plan_lines(body),
        Shape::Kinds => rows
            .iter()
            .map(|k| {
                format!(
                    "{:<16} {}{}",
                    cell(&k["id"]),
                    if k["data_bearing"] == true {
                        "data-bearing "
                    } else {
                        ""
                    },
                    if k["provisional"] == true {
                        "(baseline)"
                    } else {
                        ""
                    }
                )
            })
            .collect(),
    };
    if lines.is_empty() {
        "(none)".to_owned()
    } else {
        lines.join("\n")
    }
}

/// An import plan as lines: `+` create, `~` update (with the changed paths), `=` unchanged, `?`
/// not in the manifest (`-` when pruned).
fn plan_lines(body: &Value) -> Vec<String> {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    let mut lines: Vec<String> = body["environments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| format!("+ environment {}", text(e)))
        .collect();
    for r in body["resources"].as_array().into_iter().flatten() {
        let mark = match r["action"].as_str() {
            Some("create") => "+",
            Some("update") => "~",
            _ => "=",
        };
        let changes: Vec<&str> = r["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let changes = if changes.is_empty() {
            String::new()
        } else {
            format!(": {}", changes.join(", "))
        };
        lines.push(format!(
            "{mark} {}/{} ({}){changes}",
            text(&r["environment"]),
            text(&r["name"]),
            text(&r["kind"]),
        ));
    }
    for m in body["missing"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{} {}/{} ({}) is not in the manifest",
            if m["deleted"] == true { "-" } else { "?" },
            text(&m["environment"]),
            text(&m["name"]),
            text(&m["kind"])
        ));
    }
    lines.push(format!(
        "{}: {}",
        if body["applied"] == true {
            "applied"
        } else {
            "plan"
        },
        body["summary"]
    ));
    lines
}

/// Runs one action on the platform: `(succeeded, body)`.
pub(crate) async fn invoke(name: &str, input: &Value) -> anyhow::Result<(bool, Value)> {
    let url = std::env::var("ONE_URL").context("ONE_URL is not set")?;
    let key = std::env::var("ONE_API_KEY").context("ONE_API_KEY is not set")?;
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .post(format!("{}/v1/actions/{name}", url.trim_end_matches('/')))
        .json(&json!({ "input": input }))
        .bearer_auth(key)
        .send()
        .await
        .context("reach the platform")?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if status.is_server_error() {
        anyhow::bail!("the platform answered {status}: {body}");
    }
    Ok((status.is_success(), body))
}

async fn run(call: anyhow::Result<(&'static str, Value, Shape, bool)>) -> i32 {
    let outcome = async {
        let (name, input, shape, json) = call?;
        let (ok, body) = invoke(name, &input).await?;
        anyhow::Ok((ok, body, shape, json))
    }
    .await;
    match outcome {
        Ok((true, body, shape, json)) => {
            let text = if json {
                serde_json::to_string_pretty(&body).unwrap_or_default()
            } else {
                render(shape, &body)
            };
            let _ = writeln!(std::io::stdout(), "{text}");
            EXIT_OK
        }
        Ok((false, body, _, _)) => {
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

fn releases_call(action: ReleasesAction) -> (&'static str, Value, Shape, bool) {
    match action {
        ReleasesAction::List { resource, json } => (
            "resources.releases.list",
            json!({ "resource": resource }),
            Shape::Releases,
            json,
        ),
        ReleasesAction::Get { id, json } => (
            "resources.releases.get",
            json!({ "release": id }),
            Shape::One,
            json,
        ),
        ReleasesAction::Diff { release, to } => (
            "deployments.diff",
            crate::deployments_cli::diff_input(&release, &to),
            Shape::One,
            true,
        ),
    }
}

/// `ever-one releases …`; the exit code.
pub(crate) async fn releases(action: ReleasesAction) -> i32 {
    run(Ok(releases_call(action))).await
}

/// `ever-one env …`; the exit code.
pub(crate) async fn env(action: EnvAction) -> i32 {
    run(Ok(env_call(action))).await
}

/// `ever-one resources …`; the exit code.
pub(crate) async fn resources(action: ResourcesAction) -> i32 {
    run(resources_call(action)).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{EnvAction, ResourcesAction, Shape, env_call, render, resources_call};

    #[test]
    fn subcommands_map_to_actions() {
        let (name, input, _, _) = env_call(EnvAction::Create {
            project: "shop".into(),
            name: "staging".into(),
            protected: true,
            json: false,
        });
        assert_eq!(name, "resources.environments.create");
        assert_eq!(
            input,
            json!({ "project": "shop", "name": "staging", "protected": true })
        );
        let (name, input, _, _) = resources_call(ResourcesAction::Create {
            project: "shop".into(),
            env: "production".into(),
            kind: "app".into(),
            name: "web".into(),
            spec: Some(r#"{"image":"ghcr.io/acme/shop:1.4"}"#.into()),
            placement: None,
            labels: vec!["team=web".into()],
            json: true,
        })
        .unwrap();
        assert_eq!(name, "resources.create");
        assert_eq!(input["spec"]["image"], "ghcr.io/acme/shop:1.4");
        assert_eq!(input["labels"], json!({ "team": "web" }));
        let (name, input, _, _) = resources_call(ResourcesAction::Move {
            id: "res_x".into(),
            placement: "none".into(),
            json: false,
        })
        .unwrap();
        assert_eq!(
            (name, input["placement"].is_null()),
            ("resources.move", true)
        );
        assert!(
            resources_call(ResourcesAction::Update {
                id: "res_x".into(),
                spec: None,
                labels: vec!["no-equals".into()],
                prevent_destroy: None,
                json: false,
            })
            .is_err()
        );
    }

    #[test]
    fn lists_print_as_tables() {
        let text = render(
            Shape::Resources,
            &json!([{ "environment": "production", "name": "web", "kind": "app",
                      "status": { "phase": "pending-target" }, "generation": 1,
                      "observed_generation": 0, "id": "res_1" }]),
        );
        assert!(
            text.contains("production/web") && text.contains("pending-target"),
            "{text}"
        );
        assert_eq!(render(Shape::Environments, &json!([])), "(none)");
    }
}
