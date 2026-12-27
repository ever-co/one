//! `ever-one deploy|rollback|promote|restart|stop|start|deployments …|hooks …` (spec 031 / H10
//! decision 26): a resource's pipeline on a running platform, through `/v1/actions` as the API
//! key's account (`ONE_URL`, `ONE_API_KEY`), the same registry the console, the assistant and MCP
//! use.
//!
//! Output is a short line or table, or the action's JSON with `--json`. Exit codes as the rest of
//! the CLI: 0 done (with `--wait`, the deployment ended `ready`), 1 refused (or, with `--wait`,
//! it ended otherwise), 2 an error.

use std::io::Write as _;
use std::time::Duration;

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// How a `deploy` without `--dir` deploys: a resource through its pipeline, or a Zero project.
#[derive(Debug, Default, Clone, Args)]
#[allow(clippy::struct_excessive_bools, reason = "one per flag")]
pub(crate) struct DeployArgs {
    /// The resource (`res_…`).
    pub(crate) resource: Option<String>,
    /// A Zero project's slug: build its render and serve it (instead of a resource).
    #[arg(long, conflicts_with = "resource")]
    pub(crate) project: Option<String>,
    /// The Zero project's environment (production by default).
    #[arg(long)]
    pub(crate) env: Option<String>,
    /// The Zero project's branch, tag or commit (a resource takes `--commit`).
    #[arg(long = "ref")]
    pub(crate) git_ref: Option<String>,
    /// The commit to build (a resource).
    #[arg(long, conflicts_with_all = ["image", "release", "project"])]
    pub(crate) commit: Option<String>,
    /// An image by digest or tag (a resource): no build.
    #[arg(long, conflicts_with_all = ["release", "project"])]
    pub(crate) image: Option<String>,
    /// An earlier release (`rel_…`) to deploy again (a resource).
    #[arg(long, conflicts_with = "project")]
    pub(crate) release: Option<String>,
    /// Build again even when the commit was built before.
    #[arg(long)]
    pub(crate) force_rebuild: bool,
    /// Build without the build cache.
    #[arg(long)]
    pub(crate) no_cache: bool,
    /// Deploy outside the environment's deploy windows (audited).
    #[arg(long)]
    pub(crate) outside_window: bool,
    /// A note kept on the deployment.
    #[arg(long)]
    pub(crate) note: Option<String>,
    /// Wait until the deployment ends; exit 0 only when it ends `ready`.
    #[arg(long)]
    pub(crate) wait: bool,
    /// Like `--wait`, printing each status and phase as it changes.
    #[arg(long)]
    pub(crate) follow: bool,
    /// Print the JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// `ever-one rollback`.
#[derive(Debug, Clone, Args)]
#[allow(clippy::struct_excessive_bools, reason = "one per flag")]
pub(crate) struct RollbackArgs {
    /// The resource (`res_…`).
    pub(crate) resource: String,
    /// The release to go back to (`rel_…`; the one that served before by default).
    #[arg(long)]
    pub(crate) to: Option<String>,
    /// Keep today's configuration (variables, sizing) with the older images.
    #[arg(long)]
    pub(crate) keep_config: bool,
    /// Restore the snapshots taken before the release being rolled back.
    #[arg(long)]
    pub(crate) with_data: bool,
    /// Run the older release's release commands again.
    #[arg(long)]
    pub(crate) run_release_commands: bool,
    /// A note kept on the deployment.
    #[arg(long)]
    pub(crate) note: Option<String>,
    /// Wait until the rollback ends.
    #[arg(long)]
    pub(crate) wait: bool,
    /// Print the JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// `ever-one promote`.
#[derive(Debug, Clone, Args)]
pub(crate) struct PromoteArgs {
    /// The resource whose release is promoted (`res_…`).
    pub(crate) resource: String,
    /// The target environment's name.
    #[arg(long)]
    pub(crate) to: String,
    /// The release to promote (the resource's current one by default).
    #[arg(long)]
    pub(crate) release: Option<String>,
    /// Deploy outside the target environment's deploy windows (audited).
    #[arg(long)]
    pub(crate) outside_window: bool,
    /// A note kept on the deployment.
    #[arg(long)]
    pub(crate) note: Option<String>,
    /// Print the JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// `ever-one restart|stop|start`.
#[derive(Debug, Clone, Args)]
pub(crate) struct LifecycleArgs {
    /// The resource (`res_…`).
    pub(crate) resource: String,
    /// Wait until it ends.
    #[arg(long)]
    pub(crate) wait: bool,
    /// Print the JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// `ever-one deployments`.
#[derive(Debug, Subcommand)]
pub(crate) enum DeploymentsAction {
    /// Deployments, newest first: a resource's, a project's, or the workspace's.
    List {
        /// Only this resource's (`res_…`).
        #[arg(long)]
        resource: Option<String>,
        /// Only this project's (its slug).
        #[arg(long)]
        project: Option<String>,
        /// Only this environment's (its name; with `--project`).
        #[arg(long, requires = "project")]
        env: Option<String>,
        /// At most this many (50 at most).
        #[arg(long)]
        limit: Option<u32>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// One deployment.
    Get {
        /// The deployment (`dpl_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// A deployment's phases, notes and message.
    Logs {
        /// The deployment (`dpl_…`).
        id: String,
    },
    /// Cancel a deployment that has not finished (decision 25).
    Cancel {
        /// The deployment (`dpl_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a deployment that waits for approval (never one you asked for).
    Approve {
        /// The deployment (`dpl_…`).
        id: String,
        /// Why.
        #[arg(long)]
        comment: Option<String>,
    },
    /// Reject a deployment that waits for approval.
    Reject {
        /// The deployment (`dpl_…`).
        id: String,
        /// Why.
        #[arg(long)]
        comment: Option<String>,
    },
    /// End the pipeline that holds a resource's deploy queue when it is stuck.
    ReleaseLock {
        /// The resource (`res_…`).
        resource: String,
    },
}

/// `ever-one hooks`.
#[derive(Debug, Subcommand)]
pub(crate) enum HooksAction {
    /// Create a deploy hook; its token and signing secret are shown once.
    Create {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// What the hook is for.
        #[arg(long)]
        label: String,
        /// A resource it deploys (`res_…`; repeat for more).
        #[arg(long = "resource")]
        resources: Vec<String>,
        /// Every placed resource of this environment (`env_…`).
        #[arg(long, conflicts_with = "resources")]
        environment: Option<String>,
        /// A parameter a call may pass (`ref`, `commit`, `image`, `preview_ref`,
        /// `cancel_previous`; repeat for more).
        #[arg(long = "allow")]
        allowed_params: Vec<String>,
    },
    /// A project's deploy hooks (never their token or secret).
    List {
        /// The project's slug.
        #[arg(long)]
        project: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Revoke a deploy hook.
    Revoke {
        /// The hook (`dhk_…`).
        hook: String,
    },
    /// Rotate a deploy hook's token and secret; the new ones are shown once.
    Rotate {
        /// The hook (`dhk_…`).
        hook: String,
    },
}

/// How to print an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `{ "deployment", "program", "queued" }` or a deployment row.
    Started,
    /// `{ "items": [deployment…] }`.
    List,
    /// A deployment.
    One,
    /// A deployment's phases, notes and message.
    Logs,
    /// `{ "items": [hook…] }`.
    Hooks,
    /// The JSON as it is.
    Json,
}

/// One action to run: its name, input, how to print it, and whether to wait for the deployment.
#[derive(Debug, Clone, PartialEq)]
struct Call {
    action: &'static str,
    input: Value,
    shape: Shape,
    json: bool,
    wait: Wait,
}

/// Whether to wait for the deployment an action started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    No,
    Quiet,
    Follow,
}

const fn wait_of(wait: bool, follow: bool) -> Wait {
    if follow {
        Wait::Follow
    } else if wait {
        Wait::Quiet
    } else {
        Wait::No
    }
}

/// Puts `value` at `key` when it is set.
fn set(input: &mut Value, key: &str, value: Option<String>) {
    if let Some(v) = value {
        input[key] = Value::String(v);
    }
}

/// Puts `true` at `key` when `on`.
fn flag(input: &mut Value, key: &str, on: bool) {
    if on {
        input[key] = Value::Bool(true);
    }
}

fn deploy_call(a: DeployArgs) -> anyhow::Result<Call> {
    let mut input = json!({});
    if let Some(project) = a.project {
        input["project"] = Value::String(project);
        set(&mut input, "environment", a.env);
        set(&mut input, "ref", a.git_ref);
    } else {
        // clap drops a `requires` that conflicts with an argument given (`--ref` beside a
        // resource), so the check is here: a resource's pipeline resolves no ref.
        if a.git_ref.is_some() || a.env.is_some() {
            anyhow::bail!(
                "--ref and --env are a Zero project's (with --project); a resource takes --commit"
            );
        }
        let Some(resource) = a.resource else {
            anyhow::bail!(
                "name the resource to deploy (`ever-one deploy res_…`), or a Zero project with --project"
            );
        };
        input["resource"] = Value::String(resource);
        set(&mut input, "commit", a.commit);
        set(&mut input, "image", a.image);
        set(&mut input, "release", a.release);
        flag(&mut input, "force_rebuild", a.force_rebuild);
        flag(&mut input, "no_cache", a.no_cache);
    }
    flag(&mut input, "outside_window", a.outside_window);
    set(&mut input, "note", a.note);
    Ok(Call {
        action: "deployments.deploy",
        input,
        shape: Shape::Started,
        json: a.json,
        wait: wait_of(a.wait, a.follow),
    })
}

fn rollback_call(a: RollbackArgs) -> Call {
    let mut input = json!({ "resource": a.resource });
    set(&mut input, "to", a.to);
    flag(&mut input, "keep_config", a.keep_config);
    flag(&mut input, "with_data", a.with_data);
    flag(&mut input, "run_release_commands", a.run_release_commands);
    set(&mut input, "note", a.note);
    Call {
        action: "deployments.rollback",
        input,
        shape: Shape::Started,
        json: a.json,
        wait: wait_of(a.wait, false),
    }
}

fn promote_call(a: PromoteArgs) -> Call {
    let mut input = json!({ "resource": a.resource, "to_environment": a.to });
    set(&mut input, "release", a.release);
    flag(&mut input, "outside_window", a.outside_window);
    set(&mut input, "note", a.note);
    Call {
        action: "deployments.promote",
        input,
        shape: Shape::Started,
        json: a.json,
        wait: Wait::No,
    }
}

fn lifecycle_call(action: &'static str, a: &LifecycleArgs) -> Call {
    Call {
        action,
        input: json!({ "resource": &a.resource }),
        shape: Shape::Started,
        json: a.json,
        wait: wait_of(a.wait, false),
    }
}

fn deployments_call(action: DeploymentsAction) -> Call {
    let call = |action, input, shape, json| Call {
        action,
        input,
        shape,
        json,
        wait: Wait::No,
    };
    match action {
        DeploymentsAction::List {
            resource,
            project,
            env,
            limit,
            json,
        } => {
            let mut input = json!({});
            set(&mut input, "resource", resource);
            set(&mut input, "project", project);
            set(&mut input, "env", env);
            if let Some(limit) = limit {
                input["limit"] = json!(limit);
            }
            call("deployments.list", input, Shape::List, json)
        }
        DeploymentsAction::Get { id, json } => call(
            "deployments.get",
            json!({ "deployment": id }),
            Shape::One,
            json,
        ),
        DeploymentsAction::Logs { id } => call(
            "deployments.get",
            json!({ "deployment": id }),
            Shape::Logs,
            false,
        ),
        DeploymentsAction::Cancel { id, json } => call(
            "deployments.cancel",
            json!({ "deployment": id }),
            Shape::One,
            json,
        ),
        DeploymentsAction::Approve { id, comment } => {
            let mut input = json!({ "deployment": id });
            set(&mut input, "comment", comment);
            call("deployments.approve", input, Shape::Json, false)
        }
        DeploymentsAction::Reject { id, comment } => {
            let mut input = json!({ "deployment": id });
            set(&mut input, "comment", comment);
            call("deployments.reject", input, Shape::Json, false)
        }
        DeploymentsAction::ReleaseLock { resource } => call(
            "deployments.release_lock",
            json!({ "resource": resource }),
            Shape::Json,
            false,
        ),
    }
}

fn hooks_call(action: HooksAction) -> Call {
    let call = |action, input, shape, json| Call {
        action,
        input,
        shape,
        json,
        wait: Wait::No,
    };
    match action {
        HooksAction::Create {
            project,
            label,
            resources,
            environment,
            allowed_params,
        } => {
            let mut input = json!({ "project": project, "label": label });
            if !resources.is_empty() {
                input["resources"] = json!(resources);
            }
            set(&mut input, "environment", environment);
            if !allowed_params.is_empty() {
                input["allowed_params"] = json!(allowed_params);
            }
            // The token and secret are shown once: always as JSON.
            call("deployments.hooks_create", input, Shape::Json, true)
        }
        HooksAction::List { project, json } => call(
            "deployments.hooks_list",
            json!({ "project": project }),
            Shape::Hooks,
            json,
        ),
        HooksAction::Revoke { hook } => call(
            "deployments.hooks_revoke",
            json!({ "hook": hook }),
            Shape::Json,
            false,
        ),
        HooksAction::Rotate { hook } => call(
            "deployments.hooks_rotate",
            json!({ "hook": hook }),
            Shape::Json,
            true,
        ),
    }
}

/// `ever-one releases diff <a> <b>`'s call.
pub(crate) fn diff_input(release: &str, to: &str) -> Value {
    json!({ "release": release, "to": to })
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

/// One line of a deployment.
fn line(d: &Value) -> String {
    let release = d["release_id"].as_str().unwrap_or("-");
    let phase = d["phases"]
        .as_array()
        .and_then(|p| p.last())
        .and_then(|p| p["label"].as_str())
        .unwrap_or("-");
    format!(
        "{}  {:<16} {:<10} {:<14} {release}",
        text(&d["id"]),
        text(&d["status"]),
        d["trigger"].as_str().unwrap_or("-"),
        phase,
    )
}

fn render(shape: Shape, body: &Value) -> String {
    match shape {
        Shape::Started => {
            let id = body["deployment"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| body["deployment"]["id"].as_str().map(str::to_owned))
                .or_else(|| body["id"].as_str().map(str::to_owned));
            match id {
                Some(id) if body["queued"] == true => format!("{id} queued"),
                Some(id) => format!("{id} started"),
                None => serde_json::to_string_pretty(body).unwrap_or_default(),
            }
        }
        Shape::List => {
            let items = body["items"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return "no deployments".into();
            }
            items.iter().map(line).collect::<Vec<_>>().join("\n")
        }
        Shape::One => line(body),
        Shape::Logs => {
            let mut out = vec![line(body)];
            for p in body["phases"].as_array().into_iter().flatten() {
                out.push(format!("  {}  {}", text(&p["at"]), text(&p["label"])));
            }
            for n in body["notes"].as_array().into_iter().flatten() {
                out.push(format!(
                    "  note: {}",
                    n["text"].as_str().map_or_else(|| text(n), str::to_owned)
                ));
            }
            if let Some(m) = body["message"].as_str() {
                out.push(format!("  {m}"));
            }
            out.join("\n")
        }
        Shape::Hooks => {
            let items = body["items"].as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return "no deploy hooks".into();
            }
            items
                .iter()
                .map(|h| format!("{}  {}", text(&h["id"]), text(&h["label"])))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Shape::Json => serde_json::to_string_pretty(body).unwrap_or_default(),
    }
}

/// The deployment an answer names.
fn started_id(body: &Value) -> Option<String> {
    body["deployment"]
        .as_str()
        .or_else(|| body["deployment"]["id"].as_str())
        .or_else(|| body["id"].as_str())
        .map(str::to_owned)
}

/// A deployment's statuses that end it.
const TERMINAL: &[&str] = &[
    "ready",
    "error",
    "canceled",
    "rejected",
    "rolled_back",
    "superseded",
    "skipped",
];

/// Polls `deployments.get` until `id` ends; prints changes when following. Exit 0 on `ready`.
async fn wait_for(id: &str, follow: bool) -> anyhow::Result<i32> {
    let mut seen = String::new();
    loop {
        let (ok, d) = invoke("deployments.get", &json!({ "deployment": id })).await?;
        if !ok {
            let detail = d["detail"]
                .as_str()
                .map_or_else(|| d.to_string(), str::to_owned);
            let _ = writeln!(std::io::stderr(), "refused: {detail}");
            return Ok(EXIT_REFUSED);
        }
        let status = d["status"].as_str().unwrap_or_default();
        let now = line(&d);
        if follow && now != seen {
            let _ = writeln!(std::io::stdout(), "{now}");
        }
        seen = now;
        if TERMINAL.contains(&status) {
            if !follow {
                let _ = writeln!(std::io::stdout(), "{seen}");
            }
            if let Some(m) = d["message"].as_str().filter(|_| status != "ready") {
                let _ = writeln!(std::io::stderr(), "{m}");
            }
            return Ok(if status == "ready" {
                EXIT_OK
            } else {
                EXIT_REFUSED
            });
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn run(call: anyhow::Result<Call>) -> i32 {
    let outcome = async {
        let call = call?;
        let (ok, body) = invoke(call.action, &call.input).await?;
        anyhow::Ok((call, ok, body))
    }
    .await;
    match outcome {
        Ok((call, true, body)) => {
            let printed = if call.json {
                serde_json::to_string_pretty(&body).unwrap_or_default()
            } else {
                render(call.shape, &body)
            };
            let _ = writeln!(std::io::stdout(), "{printed}");
            let Some(id) = started_id(&body).filter(|_| call.wait != Wait::No) else {
                return EXIT_OK;
            };
            match wait_for(&id, call.wait == Wait::Follow).await {
                Ok(code) => code,
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "error: {error:#}");
                    EXIT_ERROR
                }
            }
        }
        Ok((_, false, body)) => {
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

/// `ever-one deploy <resource>` (no `--dir`); the exit code.
pub(crate) async fn deploy(args: DeployArgs) -> i32 {
    run(deploy_call(args)).await
}

/// `ever-one rollback`; the exit code.
pub(crate) async fn rollback(args: RollbackArgs) -> i32 {
    run(Ok(rollback_call(args))).await
}

/// `ever-one promote`; the exit code.
pub(crate) async fn promote(args: PromoteArgs) -> i32 {
    run(Ok(promote_call(args))).await
}

/// `ever-one restart|stop|start` (`deployments.restart|stop|start`); the exit code.
pub(crate) async fn lifecycle(action: &'static str, args: LifecycleArgs) -> i32 {
    run(Ok(lifecycle_call(action, &args))).await
}

/// `ever-one deployments …`; the exit code.
pub(crate) async fn deployments(action: DeploymentsAction) -> i32 {
    run(Ok(deployments_call(action))).await
}

/// `ever-one hooks …`; the exit code.
pub(crate) async fn hooks(action: HooksAction) -> i32 {
    run(Ok(hooks_call(action))).await
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::json;

    use super::{
        DeployArgs, DeploymentsAction, HooksAction, LifecycleArgs, PromoteArgs, RollbackArgs,
        Shape, Wait, deploy_call, deployments_call, hooks_call, lifecycle_call, promote_call,
        render, rollback_call,
    };

    #[derive(Debug, Parser)]
    struct Deploy {
        #[command(flatten)]
        args: DeployArgs,
    }

    fn deploy(args: &[&str]) -> Result<DeployArgs, clap::Error> {
        Deploy::try_parse_from(std::iter::once("deploy").chain(args.iter().copied()))
            .map(|d| d.args)
    }

    #[test]
    fn deploy_maps_its_flags_to_the_action() {
        let call = deploy_call(
            deploy(&[
                "res_1",
                "--commit",
                "abc123",
                "--force-rebuild",
                "--no-cache",
                "--note",
                "hi",
                "--follow",
            ])
            .unwrap(),
        )
        .unwrap();
        assert_eq!(call.action, "deployments.deploy");
        assert_eq!(
            call.input,
            json!({ "resource": "res_1", "commit": "abc123", "force_rebuild": true,
                    "no_cache": true, "note": "hi" })
        );
        assert_eq!(call.wait, Wait::Follow);
        let call = deploy_call(deploy(&["res_1", "--image", "reg/x@sha256:1", "--wait"]).unwrap())
            .unwrap();
        assert_eq!(
            call.input,
            json!({ "resource": "res_1", "image": "reg/x@sha256:1" })
        );
        assert_eq!(call.wait, Wait::Quiet);
        // A Zero project, with its environment and ref.
        let call = deploy_call(
            deploy(&["--project", "shop", "--env", "staging", "--ref", "main"]).unwrap(),
        )
        .unwrap();
        assert_eq!(
            call.input,
            json!({ "project": "shop", "environment": "staging", "ref": "main" })
        );
        // At most one of commit, image and release; `--ref` only for a project; something to deploy.
        assert!(deploy(&["res_1", "--commit", "a", "--image", "b"]).is_err());
        assert!(deploy_call(deploy(&["res_1", "--ref", "main"]).unwrap()).is_err());
        assert!(deploy_call(deploy(&["res_1", "--env", "staging"]).unwrap()).is_err());
        assert!(deploy_call(deploy(&[]).unwrap()).is_err());
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "one case per command")]
    fn every_command_maps_to_its_action() {
        let call = rollback_call(RollbackArgs {
            resource: "res_1".into(),
            to: Some("rel_1".into()),
            keep_config: true,
            with_data: false,
            run_release_commands: true,
            note: None,
            wait: false,
            json: false,
        });
        assert_eq!(call.action, "deployments.rollback");
        assert_eq!(
            call.input,
            json!({ "resource": "res_1", "to": "rel_1", "keep_config": true,
                    "run_release_commands": true })
        );
        let call = promote_call(PromoteArgs {
            resource: "res_1".into(),
            to: "production".into(),
            release: None,
            outside_window: true,
            note: None,
            json: false,
        });
        assert_eq!(call.action, "deployments.promote");
        assert_eq!(
            call.input,
            json!({ "resource": "res_1", "to_environment": "production", "outside_window": true })
        );
        for action in [
            "deployments.restart",
            "deployments.stop",
            "deployments.start",
        ] {
            let call = lifecycle_call(
                action,
                &LifecycleArgs {
                    resource: "res_1".into(),
                    wait: false,
                    json: false,
                },
            );
            assert_eq!(
                (call.action, call.input),
                (action, json!({ "resource": "res_1" }))
            );
        }
        let cases = [
            (
                DeploymentsAction::List {
                    resource: Some("res_1".into()),
                    project: None,
                    env: None,
                    limit: Some(5),
                    json: false,
                },
                "deployments.list",
                json!({ "resource": "res_1", "limit": 5 }),
            ),
            (
                DeploymentsAction::Get {
                    id: "dpl_1".into(),
                    json: false,
                },
                "deployments.get",
                json!({ "deployment": "dpl_1" }),
            ),
            (
                DeploymentsAction::Logs { id: "dpl_1".into() },
                "deployments.get",
                json!({ "deployment": "dpl_1" }),
            ),
            (
                DeploymentsAction::Cancel {
                    id: "dpl_1".into(),
                    json: false,
                },
                "deployments.cancel",
                json!({ "deployment": "dpl_1" }),
            ),
            (
                DeploymentsAction::Approve {
                    id: "dpl_1".into(),
                    comment: Some("ok".into()),
                },
                "deployments.approve",
                json!({ "deployment": "dpl_1", "comment": "ok" }),
            ),
            (
                DeploymentsAction::Reject {
                    id: "dpl_1".into(),
                    comment: None,
                },
                "deployments.reject",
                json!({ "deployment": "dpl_1" }),
            ),
            (
                DeploymentsAction::ReleaseLock {
                    resource: "res_1".into(),
                },
                "deployments.release_lock",
                json!({ "resource": "res_1" }),
            ),
        ];
        for (action, name, input) in cases {
            let call = deployments_call(action);
            assert_eq!((call.action, call.input), (name, input));
        }
        let call = hooks_call(HooksAction::Create {
            project: "shop".into(),
            label: "ci".into(),
            resources: vec!["res_1".into(), "res_2".into()],
            environment: None,
            allowed_params: vec!["commit".into()],
        });
        assert_eq!(call.action, "deployments.hooks_create");
        assert_eq!(
            call.input,
            json!({ "project": "shop", "label": "ci", "resources": ["res_1", "res_2"],
                    "allowed_params": ["commit"] })
        );
        assert!(call.json, "a new hook's token is printed as it is");
        for (action, name) in [
            (
                HooksAction::List {
                    project: "shop".into(),
                    json: false,
                },
                "deployments.hooks_list",
            ),
            (
                HooksAction::Revoke {
                    hook: "dhk_1".into(),
                },
                "deployments.hooks_revoke",
            ),
            (
                HooksAction::Rotate {
                    hook: "dhk_1".into(),
                },
                "deployments.hooks_rotate",
            ),
        ] {
            assert_eq!(hooks_call(action).action, name);
        }
    }

    #[test]
    fn answers_print_as_short_lines() {
        assert_eq!(
            render(
                Shape::Started,
                &json!({ "deployment": "dpl_1", "queued": true })
            ),
            "dpl_1 queued"
        );
        let d = json!({ "id": "dpl_1", "status": "ready", "trigger": "manual",
                        "release_id": "rel_1",
                        "phases": [{ "label": "build", "at": "t1" }, { "label": "finish", "at": "t2" }],
                        "notes": [{ "text": "a note" }], "message": null });
        let logs = render(Shape::Logs, &d);
        assert!(logs.starts_with("dpl_1  ready"), "{logs}");
        assert!(
            logs.contains("t1  build") && logs.contains("note: a note"),
            "{logs}"
        );
        assert_eq!(
            render(Shape::List, &json!({ "items": [] })),
            "no deployments"
        );
    }

    /// A-H10-12: every route the plugin documents has a command (an environment's deploy and a
    /// bare rollout are `ever-one call`'s, like every other action; the hook URL is a CI job's).
    #[cfg(feature = "plugin-deployments")]
    #[test]
    #[allow(clippy::too_many_lines, reason = "one call per command")]
    fn every_documented_action_has_a_command() {
        use ever_one_http_api::HttpSurface as _;
        let id = || "x".to_owned();
        let lifecycle = || LifecycleArgs {
            resource: id(),
            wait: false,
            json: false,
        };
        let mut covered: Vec<&str> = vec![
            deploy_call(DeployArgs {
                resource: Some(id()),
                ..DeployArgs::default()
            })
            .unwrap()
            .action,
            rollback_call(RollbackArgs {
                resource: id(),
                to: None,
                keep_config: false,
                with_data: false,
                run_release_commands: false,
                note: None,
                wait: false,
                json: false,
            })
            .action,
            promote_call(PromoteArgs {
                resource: id(),
                to: id(),
                release: None,
                outside_window: false,
                note: None,
                json: false,
            })
            .action,
            lifecycle_call("deployments.restart", &lifecycle()).action,
            lifecycle_call("deployments.stop", &lifecycle()).action,
            lifecycle_call("deployments.start", &lifecycle()).action,
            // `ever-one releases diff` (resources_cli).
            "deployments.diff",
        ];
        for action in [
            DeploymentsAction::List {
                resource: None,
                project: None,
                env: None,
                limit: None,
                json: false,
            },
            DeploymentsAction::Get {
                id: id(),
                json: false,
            },
            DeploymentsAction::Cancel {
                id: id(),
                json: false,
            },
            DeploymentsAction::Approve {
                id: id(),
                comment: None,
            },
            DeploymentsAction::Reject {
                id: id(),
                comment: None,
            },
            DeploymentsAction::ReleaseLock { resource: id() },
        ] {
            covered.push(deployments_call(action).action);
        }
        for action in [
            HooksAction::Create {
                project: id(),
                label: id(),
                resources: vec![],
                environment: None,
                allowed_params: vec![],
            },
            HooksAction::List {
                project: id(),
                json: false,
            },
            HooksAction::Revoke { hook: id() },
            HooksAction::Rotate { hook: id() },
        ] {
            covered.push(hooks_call(action).action);
        }
        let doc = ever_one_plugin_deployments::DeploymentsPlugin::new()
            .openapi()
            .expect("the plugin describes its routes");
        let doc = serde_json::to_value(doc).unwrap();
        let operations: Vec<String> = doc["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|ops| ops.as_object().unwrap().values())
            .filter_map(|op| op["operationId"].as_str())
            .map(|id| id.split(':').next().unwrap_or_default().to_owned())
            .collect();
        assert!(operations.len() >= 19, "{operations:?}");
        for action in &operations {
            if [
                "deployments.deploy_environment",
                "deployments.rollouts.start",
                "deployments.hook_called",
            ]
            .contains(&action.as_str())
            {
                continue;
            }
            assert!(
                covered.contains(&action.as_str()),
                "`{action}` has no command"
            );
        }
    }
}
