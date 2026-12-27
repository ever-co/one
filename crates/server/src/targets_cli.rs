//! `ever-one targets …` (spec 024 / H03 §5): where a workspace's things can run, on a running
//! platform, through `/v1/actions` as the API key's account (`ONE_URL`, `ONE_API_KEY`): the same
//! actions the routes under `/v1/compute/targets`, the console and MCP run.
//!
//! Output is a short table (the list) or the object's JSON; `--json` prints the action's JSON as
//! it is. Exit codes as the rest of the CLI: 0 done, 1 refused, 2 an error.

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// `ever-one targets`.
#[derive(Debug, Subcommand)]
pub(crate) enum TargetsAction {
    /// List the workspace's own targets and the platform targets offered to it.
    List {
        /// `all`, `workspace`, `platform`, or (staff) `installation`.
        #[arg(long, default_value = "all")]
        scope: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one target.
    Get {
        /// The target's id (`tgt_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what one target can do and what it has room for.
    Capabilities {
        /// The target's id (`tgt_…`).
        id: String,
    },
    /// Create a `kubernetes`, `gitops` or (tests) `fake` target. Node targets come with servers.
    Create {
        /// `kubernetes`, `gitops` or `fake`.
        kind: String,
        /// Lowercase letters, digits and hyphens; unique in its scope.
        name: String,
        /// A label, `key=value` (repeat for more).
        #[arg(long = "label")]
        labels: Vec<String>,
        /// The kind's settings as JSON (`{"profile":"slow"}`). Never a secret value.
        #[arg(long)]
        config: Option<String>,
        /// Staff: create a platform target instead of one of this workspace.
        #[arg(long)]
        platform: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a target (a node target goes with its server).
    Delete {
        /// The target's id (`tgt_…`).
        id: String,
    },
    /// Staff: offer a platform target to one workspace or to a plan.
    Offer {
        /// The target's id (`tgt_…`).
        id: String,
        /// The workspace to offer it to.
        #[arg(long)]
        workspace: Option<String>,
        /// The plan whose workspaces get it.
        #[arg(long)]
        plan: Option<String>,
        /// The isolation level the target enforces for it: `trusted` (default), `hardened`,
        /// `sandboxed` or `vm`.
        #[arg(long)]
        isolation: Option<String>,
    },
    /// Staff: withdraw an offer.
    Unoffer {
        /// The target's id (`tgt_…`).
        id: String,
        /// The workspace the offer names.
        #[arg(long)]
        workspace: Option<String>,
        /// The plan the offer names.
        #[arg(long)]
        plan: Option<String>,
    },
}

/// `ever-one placement-policy`.
#[derive(Debug, Subcommand)]
pub(crate) enum PlacementPolicyAction {
    /// Show the workspace's placement policy and its earlier versions.
    Show,
    /// Write a new version of the policy. A rule left out is not applied; with no rule at all
    /// the policy allows everything again. It applies to the next placement.
    Set {
        /// A target kind resources may be placed on (repeat for more).
        #[arg(long = "kind")]
        kinds: Vec<String>,
        /// A region a target must be in (repeat for more).
        #[arg(long = "region")]
        regions: Vec<String>,
        /// The least isolation a platform target's offer must state: `trusted`, `hardened`,
        /// `sandboxed` or `vm`.
        #[arg(long)]
        min_isolation: Option<String>,
        /// The most a target may state as its hourly cost, in millionths of a dollar.
        #[arg(long)]
        max_hourly_cost_micro_usd: Option<i64>,
    },
}

/// The action a policy subcommand runs.
fn policy_call(action: PlacementPolicyAction) -> (&'static str, Value) {
    match action {
        PlacementPolicyAction::Show => ("compute.placement_policies.get", json!({})),
        PlacementPolicyAction::Set {
            kinds,
            regions,
            min_isolation,
            max_hourly_cost_micro_usd,
        } => {
            let mut input = Map::new();
            if !kinds.is_empty() {
                input.insert("allowed_target_kinds".into(), json!(kinds));
            }
            if !regions.is_empty() {
                input.insert("allowed_regions".into(), json!(regions));
            }
            if let Some(level) = min_isolation {
                input.insert("min_isolation".into(), Value::String(level));
            }
            if let Some(cost) = max_hourly_cost_micro_usd {
                input.insert("max_hourly_cost_micro_usd".into(), json!(cost));
            }
            ("compute.placement_policies.set", Value::Object(input))
        }
    }
}

/// The action a subcommand runs: `(name, input, table, json)`.
fn call(action: TargetsAction) -> anyhow::Result<(&'static str, Value, bool, bool)> {
    Ok(match action {
        TargetsAction::List { scope, json } => (
            "compute.targets.list",
            json!({ "scope": scope }),
            true,
            json,
        ),
        TargetsAction::Get { id, json } => {
            ("compute.targets.get", json!({ "target": id }), false, json)
        }
        TargetsAction::Capabilities { id } => (
            "compute.targets.capabilities",
            json!({ "target": id }),
            false,
            true,
        ),
        TargetsAction::Create {
            kind,
            name,
            labels,
            config,
            platform,
            json,
        } => {
            let mut input = Map::new();
            input.insert("kind".into(), Value::String(kind));
            input.insert("name".into(), Value::String(name));
            if !labels.is_empty() {
                let mut map = Map::new();
                for label in labels {
                    let (key, value) = label
                        .split_once('=')
                        .with_context(|| format!("`{label}` is not key=value"))?;
                    map.insert(key.to_owned(), Value::String(value.to_owned()));
                }
                input.insert("labels".into(), Value::Object(map));
            }
            if let Some(config) = config {
                let config: Value =
                    serde_json::from_str(&config).context("--config is not JSON")?;
                input.insert("config".into(), config);
            }
            if platform {
                input.insert("scope".into(), Value::String("platform".into()));
            }
            ("compute.targets.create", Value::Object(input), false, json)
        }
        TargetsAction::Delete { id } => (
            "compute.targets.delete",
            json!({ "target": id }),
            false,
            true,
        ),
        TargetsAction::Offer {
            id,
            workspace,
            plan,
            isolation,
        } => {
            let mut input = offer_input(id, workspace, plan);
            if let Some(level) = isolation {
                input.insert("isolation_level".into(), Value::String(level));
            }
            ("compute.targets.offer", Value::Object(input), false, true)
        }
        TargetsAction::Unoffer {
            id,
            workspace,
            plan,
        } => (
            "compute.targets.unoffer",
            Value::Object(offer_input(id, workspace, plan)),
            false,
            true,
        ),
    })
}

fn offer_input(id: String, workspace: Option<String>, plan: Option<String>) -> Map<String, Value> {
    let mut input = Map::new();
    input.insert("target".into(), Value::String(id));
    if let Some(workspace) = workspace {
        input.insert("workspace".into(), Value::String(workspace));
    }
    if let Some(plan) = plan {
        input.insert("plan".into(), Value::String(plan));
    }
    input
}

/// The list as a table: one target per line.
fn table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<10} {:<11} {:<12} NAME",
        "ID", "SCOPE", "KIND", "HEALTH"
    )];
    for t in body.as_array().into_iter().flatten() {
        let text = |key: &str| t[key].as_str().unwrap_or("-").to_owned();
        lines.push(format!(
            "{:<31} {:<10} {:<11} {:<12} {}",
            text("id"),
            text("scope"),
            text("kind"),
            text("health"),
            text("name")
        ));
    }
    lines.join("\n")
}

/// Runs one action and prints its answer; the exit code.
async fn run(call: anyhow::Result<(&'static str, Value, bool, bool)>) -> i32 {
    let outcome = async {
        let (name, input, list, json) = call?;
        let (ok, body) = invoke(name, &input).await?;
        anyhow::Ok((ok, body, list, json))
    }
    .await;
    match outcome {
        Ok((true, body, list, json)) => {
            let text = if list && !json {
                table(&body)
            } else {
                serde_json::to_string_pretty(&body).unwrap_or_default()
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

/// `ever-one targets …`; the exit code.
pub(crate) async fn targets(action: TargetsAction) -> i32 {
    run(call(action)).await
}

/// `ever-one placement-policy …`; the exit code.
pub(crate) async fn placement_policy(action: PlacementPolicyAction) -> i32 {
    let (name, input) = policy_call(action);
    run(Ok((name, input, false, true))).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{PlacementPolicyAction, TargetsAction, call, policy_call, table};

    #[test]
    fn subcommands_map_to_actions() {
        let (name, input, list, _) = call(TargetsAction::List {
            scope: "platform".into(),
            json: false,
        })
        .unwrap();
        assert_eq!(
            (name, input, list),
            ("compute.targets.list", json!({ "scope": "platform" }), true)
        );

        let (name, input, _, _) = call(TargetsAction::Create {
            kind: "fake".into(),
            name: "lab".into(),
            labels: vec!["team=payments".into(), "tier=test".into()],
            config: Some(r#"{"profile":"slow"}"#.into()),
            platform: true,
            json: false,
        })
        .unwrap();
        assert_eq!(name, "compute.targets.create");
        assert_eq!(
            input,
            json!({ "kind": "fake", "name": "lab", "scope": "platform",
                    "labels": { "team": "payments", "tier": "test" },
                    "config": { "profile": "slow" } })
        );

        let (name, input, _, _) = call(TargetsAction::Offer {
            id: "tgt_1".into(),
            workspace: Some("ws".into()),
            plan: None,
            isolation: Some("hardened".into()),
        })
        .unwrap();
        assert_eq!(name, "compute.targets.offer");
        assert_eq!(
            input,
            json!({ "target": "tgt_1", "workspace": "ws", "isolation_level": "hardened" })
        );

        // A label without `=` and a config that is not JSON are refused before any call.
        assert!(
            call(TargetsAction::Create {
                kind: "fake".into(),
                name: "lab".into(),
                labels: vec!["oops".into()],
                config: None,
                platform: false,
                json: false,
            })
            .is_err()
        );
        assert!(
            call(TargetsAction::Create {
                kind: "fake".into(),
                name: "lab".into(),
                labels: Vec::new(),
                config: Some("{".into()),
                platform: false,
                json: false,
            })
            .is_err()
        );
    }

    #[test]
    fn policy_subcommands_map_to_actions() {
        assert_eq!(
            policy_call(PlacementPolicyAction::Show),
            ("compute.placement_policies.get", json!({}))
        );
        assert_eq!(
            policy_call(PlacementPolicyAction::Set {
                kinds: vec!["node".into(), "kubernetes".into()],
                regions: vec!["eu-central".into()],
                min_isolation: Some("hardened".into()),
                max_hourly_cost_micro_usd: Some(250_000),
            }),
            (
                "compute.placement_policies.set",
                json!({ "allowed_target_kinds": ["node", "kubernetes"],
                        "allowed_regions": ["eu-central"], "min_isolation": "hardened",
                        "max_hourly_cost_micro_usd": 250_000 })
            )
        );
        // No rule at all: the empty policy, which allows everything again.
        assert_eq!(
            policy_call(PlacementPolicyAction::Set {
                kinds: Vec::new(),
                regions: Vec::new(),
                min_isolation: None,
                max_hourly_cost_micro_usd: None,
            }),
            ("compute.placement_policies.set", json!({}))
        );
    }

    #[test]
    fn the_list_is_a_table() {
        let text = table(&json!([
            { "id": "tgt_a", "scope": "workspace", "kind": "node", "health": "healthy", "name": "box-1" },
            { "id": "tgt_b", "scope": "platform", "kind": "fake", "health": "unknown", "name": "shared" },
        ]));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("ID"));
        assert!(lines[1].contains("tgt_a") && lines[1].ends_with("box-1"));
        assert!(lines[2].contains("platform") && lines[2].contains("unknown"));
    }
}
