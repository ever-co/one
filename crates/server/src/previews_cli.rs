//! `ever-one previews …` (spec 033 / H12 decision 24): a project's preview environments on a
//! running platform, through `/v1/actions` as the API key's account (`ONE_URL`, `ONE_API_KEY`): the
//! same actions the routes under `/v1/previews`, the console and MCP run.
//!
//! Output is a short table (the list) or the object's JSON; `--json` prints the action's JSON as
//! it is. Exit codes as the rest of the CLI: 0 done, 1 refused, 2 an error.

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// `ever-one previews`.
#[derive(Debug, Subcommand)]
pub(crate) enum PreviewsAction {
    /// List a project's previews.
    List {
        /// The project's slug.
        project: String,
        /// Destroyed ones too.
        #[arg(long)]
        all: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one preview.
    Get {
        /// The preview's id (`prv_…`).
        id: String,
    },
    /// Create or update a project's preview of a ref (`feature/x`, `pr:42`, a commit).
    Create {
        /// The project's slug.
        project: String,
        /// The ref.
        #[arg(name = "ref")]
        reference: String,
        /// A full commit id to deploy.
        #[arg(long)]
        commit: Option<String>,
        /// An image built outside CI, by digest (`registry/repo@sha256:…`).
        #[arg(long)]
        image: Option<String>,
    },
    /// Destroy a preview.
    Destroy {
        /// The preview's id (`prv_…`).
        id: String,
    },
    /// Approve an untrusted pull request's preview at the head commit you looked at.
    Approve {
        /// The preview's id (`prv_…`).
        id: String,
        /// The head commit you looked at; refused if the pull request has moved since.
        #[arg(long)]
        head_sha: String,
    },
    /// Wake a sleeping preview.
    Wake {
        /// The preview's id (`prv_…`).
        id: String,
    },
    /// Keep a preview 30 more days.
    Extend {
        /// The preview's id (`prv_…`).
        id: String,
    },
    /// Show a project's preview settings, or replace them with `--set`.
    Settings {
        /// The project's slug.
        project: String,
        /// The new settings as JSON (`{"pull_requests":"on","max_active":3}`); keys left out
        /// take their defaults.
        #[arg(long)]
        set: Option<String>,
    },
}

/// The action a subcommand runs: `(name, input, table)`.
fn call(action: PreviewsAction) -> anyhow::Result<(&'static str, Value, bool)> {
    Ok(match action {
        PreviewsAction::List { project, all, json } => (
            "previews.list",
            json!({ "project": project, "destroyed": all }),
            !json,
        ),
        PreviewsAction::Get { id } => ("previews.get", json!({ "preview": id }), false),
        PreviewsAction::Create {
            project,
            reference,
            commit,
            image,
        } => {
            let mut input = Map::new();
            input.insert("project".into(), Value::String(project));
            input.insert("ref".into(), Value::String(reference));
            if let Some(commit) = commit {
                input.insert("commit".into(), Value::String(commit));
            }
            if let Some(image) = image {
                input.insert("image".into(), Value::String(image));
            }
            ("previews.create", Value::Object(input), false)
        }
        PreviewsAction::Destroy { id } => ("previews.destroy", json!({ "preview": id }), false),
        PreviewsAction::Approve { id, head_sha } => (
            "previews.approve",
            json!({ "preview": id, "head_sha": head_sha }),
            false,
        ),
        PreviewsAction::Wake { id } => ("previews.wake", json!({ "preview": id }), false),
        PreviewsAction::Extend { id } => ("previews.extend", json!({ "preview": id }), false),
        PreviewsAction::Settings { project, set } => match set {
            None => (
                "previews.settings_get",
                json!({ "project": project }),
                false,
            ),
            Some(text) => {
                let settings: Value = serde_json::from_str(&text).context("--set is not JSON")?;
                (
                    "previews.settings_set",
                    json!({ "project": project, "settings": settings }),
                    false,
                )
            }
        },
    })
}

/// The list as a table: one preview per line.
fn table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<17} {:<10} {:<25} REF",
        "ID", "STATUS", "TRUST", "EXPIRES"
    )];
    let items = body["previews"]
        .as_array()
        .or_else(|| body.as_array())
        .cloned()
        .unwrap_or_default();
    for p in &items {
        let text = |key: &str| p[key].as_str().unwrap_or("-").to_owned();
        lines.push(format!(
            "{:<31} {:<17} {:<10} {:<25} {}",
            text("id"),
            text("status"),
            text("trust"),
            text("expires_at"),
            text("ref_key")
        ));
    }
    lines.join("\n")
}

/// `ever-one previews …`; the exit code.
pub(crate) async fn previews(action: PreviewsAction) -> i32 {
    let outcome = async {
        let (name, input, list) = call(action)?;
        let (ok, body) = invoke(name, &input).await?;
        anyhow::Ok((ok, body, list))
    }
    .await;
    match outcome {
        Ok((true, body, list)) => {
            let text = if list {
                table(&body)
            } else {
                serde_json::to_string_pretty(&body).unwrap_or_default()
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

    use super::{PreviewsAction, call, table};

    #[test]
    fn subcommands_map_to_actions() {
        let cases = [
            (
                PreviewsAction::List {
                    project: "shop".into(),
                    all: true,
                    json: false,
                },
                "previews.list",
                json!({ "project": "shop", "destroyed": true }),
            ),
            (
                PreviewsAction::Create {
                    project: "shop".into(),
                    reference: "feature/x".into(),
                    commit: Some("a".repeat(40)),
                    image: None,
                },
                "previews.create",
                json!({ "project": "shop", "ref": "feature/x", "commit": "a".repeat(40) }),
            ),
            (
                PreviewsAction::Approve {
                    id: "prv_1".into(),
                    head_sha: "b".repeat(40),
                },
                "previews.approve",
                json!({ "preview": "prv_1", "head_sha": "b".repeat(40) }),
            ),
            (
                PreviewsAction::Wake { id: "prv_1".into() },
                "previews.wake",
                json!({ "preview": "prv_1" }),
            ),
            (
                PreviewsAction::Extend { id: "prv_1".into() },
                "previews.extend",
                json!({ "preview": "prv_1" }),
            ),
            (
                PreviewsAction::Destroy { id: "prv_1".into() },
                "previews.destroy",
                json!({ "preview": "prv_1" }),
            ),
            (
                PreviewsAction::Settings {
                    project: "shop".into(),
                    set: None,
                },
                "previews.settings_get",
                json!({ "project": "shop" }),
            ),
            (
                PreviewsAction::Settings {
                    project: "shop".into(),
                    set: Some(r#"{"max_active":3}"#.into()),
                },
                "previews.settings_set",
                json!({ "project": "shop", "settings": { "max_active": 3 } }),
            ),
        ];
        for (action, name, input) in cases {
            let (n, i, _) = call(action).unwrap();
            assert_eq!((n, i), (name, input));
        }
        assert!(
            call(PreviewsAction::Settings {
                project: "shop".into(),
                set: Some("{".into()),
            })
            .is_err()
        );
    }

    #[test]
    fn the_list_is_a_table() {
        let text = table(&json!({ "previews": [
            { "id": "prv_1", "status": "ready", "trust": "trusted",
              "expires_at": "2026-12-23T00:00:00Z", "ref_key": "pr:42" }
        ] }));
        assert!(text.lines().nth(1).unwrap().contains("pr:42"), "{text}");
        assert_eq!(text.lines().count(), 2);
    }
}
