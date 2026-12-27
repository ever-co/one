//! `ever-one sources …` (spec 029 / H08 §5): a workspace's Git connections and resource sources
//! on a running platform, through `/v1/actions` as the API key's account (`ONE_URL`,
//! `ONE_API_KEY`) — the same registry the console, the assistant and MCP use.
//!
//! Secrets never go on the command line (shell history, the process list): a token or password
//! is read from an environment variable the person names (`--token-env`, `--password-env`).
//! Exit codes as the rest of the CLI: 0 done, 1 refused, 2 an error.

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// `ever-one sources`.
#[derive(Debug, Subcommand)]
#[allow(
    clippy::large_enum_variant,
    reason = "command-line arguments, parsed once per process"
)]
pub(crate) enum SourcesAction {
    /// List the workspace's connections to Git hosts.
    Connections {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Link a Git host: an app installation, a token, a user and password, an SSH key the platform
    /// generates (`--kind ssh_key`, for a Git server: add the public key it prints to the
    /// server), the workspace's OAuth application on a Gitea or Forgejo instance (`--kind
    /// oauth_app`, then `sources authorize`), or public repositories only. The host must prove
    /// the link.
    Connect {
        /// The Git host provider (`github`, `gitlab`, …).
        host: String,
        /// `installation`, `token`, `basic`, `ssh_key`, `oauth_app` or `none`.
        #[arg(long)]
        kind: String,
        /// The OAuth application's client id (`--kind oauth_app`).
        #[arg(long)]
        client_id: Option<String>,
        /// The environment variable holding its client secret (`--kind oauth_app`).
        #[arg(long, default_value = "ONE_SOURCE_CLIENT_SECRET")]
        client_secret_env: String,
        /// The app installation's id (`--kind installation`).
        #[arg(long)]
        installation: Option<String>,
        /// The workspace's own App the installation belongs to (`happ_…`).
        #[arg(long)]
        app: Option<String>,
        /// The environment variable holding the token (`--kind token`).
        #[arg(long, default_value = "ONE_SOURCE_TOKEN")]
        token_env: String,
        /// The user (`--kind basic`, or a token's HTTPS user).
        #[arg(long)]
        user: Option<String>,
        /// The environment variable holding the password (`--kind basic`).
        #[arg(long, default_value = "ONE_SOURCE_PASSWORD")]
        password_env: String,
        /// A label.
        #[arg(long)]
        label: Option<String>,
        /// A self-managed instance's address.
        #[arg(long)]
        base_url: Option<String>,
        /// The address builders on a private network clone through.
        #[arg(long)]
        internal_url: Option<String>,
        /// `--kind ssh_key`: the server's host key you checked (`SHA256:…`); taken on first
        /// contact when absent.
        #[arg(long)]
        host_key: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// The workspace's own Git host Apps (never a secret), with where to install each.
    Apps,
    /// Register the workspace's own App on a Git host (GitHub's manifest flow): prints the form
    /// (`post_url` and `manifest`) a browser signed in to this workspace posts to the host.
    AppRegister {
        /// The Git host provider (`github`).
        host: String,
        /// The App's name on the host.
        #[arg(long)]
        name: Option<String>,
        /// A GitHub Enterprise Server's address.
        #[arg(long)]
        web_base: Option<String>,
        /// The organization that will own the App.
        #[arg(long)]
        organization: Option<String>,
    },
    /// Forget one of the workspace's own Apps and erase its secrets.
    AppRemove {
        /// The App's id (`happ_…`).
        app: String,
    },
    /// Start authorizing an `oauth_app` connection: prints the host's page to open in a browser
    /// signed in to this workspace (also reconnects one whose grant lapsed).
    Authorize {
        /// The connection's id (`con_…`).
        connection: String,
    },
    /// Accept the new SSH host key of a connection's server, after checking its fingerprint
    /// with the server's administrator.
    AcceptHostKey {
        /// The connection's id (`con_…`).
        connection: String,
        /// The fingerprint you checked (`SHA256:…`).
        #[arg(long)]
        fingerprint: String,
    },
    /// Unlink a connection no resource source uses.
    Disconnect {
        /// The connection's id (`con_…`).
        connection: String,
    },
    /// Search the repositories a connection can read.
    Repos {
        /// The connection's id (`con_…`).
        connection: String,
        /// A name filter.
        #[arg(long)]
        query: Option<String>,
        /// The page (from 1).
        #[arg(long)]
        page: Option<u32>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// A repository's branches.
    Branches {
        /// The connection's id (`con_…`).
        connection: String,
        /// `owner/name`.
        repo: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// A repository's tags, newest first.
    Tags {
        /// The connection's id (`con_…`).
        connection: String,
        /// `owner/name`.
        repo: String,
        /// The page (from 1).
        #[arg(long)]
        page: Option<u32>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// A repository's files under a path at a ref.
    Tree {
        /// The connection's id (`con_…`).
        connection: String,
        /// `owner/name`.
        repo: String,
        /// A branch, tag (`refs/tags/v1`) or commit.
        #[arg(long = "ref")]
        git_ref: String,
        /// A directory.
        #[arg(long)]
        path: Option<String>,
        /// At most this many entries.
        #[arg(long)]
        limit: Option<u32>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// A resource's Git source and its health, checked against the host now.
    Check {
        /// The resource's id (`res_…`).
        resource: String,
    },
    /// Create a resource's generic webhook: the URL a Git server calls after a push. Prints the
    /// secret once.
    HookCreate {
        /// The resource's id (`res_…`).
        resource: String,
    },
    /// Replace the secret of a resource's generic webhook. Prints the new one once.
    HookRotate {
        /// The resource's id (`res_…`).
        resource: String,
    },
    /// A resource's latest uploads (`ever-one deploy --dir` sends them).
    Uploads {
        /// The resource's id (`res_…`).
        resource: String,
    },
    /// One upload: its status (refused ones name the reason), size, entries and SHA-256.
    Upload {
        /// The upload's id (`upl_…`).
        upload: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    One,
    Connections,
    Repos,
    Refs,
    Tree,
}

fn put(input: &mut Value, key: &str, value: Option<Value>) {
    if let (Some(map), Some(v)) = (input.as_object_mut(), value) {
        map.insert(key.to_owned(), v);
    }
}

/// An action whose one input is a resource, answered as JSON.
fn on_resource(action: &'static str, resource: &str) -> (&'static str, Value, Shape, bool) {
    (action, json!({ "resource": resource }), Shape::One, true)
}

/// The action, its input, how its answer prints, and whether to print JSON. `env` reads an
/// environment variable (the process's in the binary, a fixed map in tests).
#[allow(clippy::too_many_lines, reason = "one arm per subcommand")]
fn sources_call(
    action: SourcesAction,
    env: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        SourcesAction::Connections { json } => {
            ("sources.connections", json!({}), Shape::Connections, json)
        }
        SourcesAction::Connect {
            host,
            kind,
            client_id,
            client_secret_env,
            installation,
            app,
            token_env,
            user,
            password_env,
            label,
            base_url,
            internal_url,
            host_key,
            json,
        } => {
            let mut input = json!({ "host": host, "kind": kind });
            put(&mut input, "host_key", host_key.map(Value::from));
            put(&mut input, "client_id", client_id.map(Value::from));
            put(&mut input, "app", app.map(Value::from));
            put(&mut input, "installation", installation.map(Value::from));
            put(&mut input, "user", user.map(Value::from));
            put(&mut input, "label", label.map(Value::from));
            put(&mut input, "base_url", base_url.map(Value::from));
            put(&mut input, "internal_url", internal_url.map(Value::from));
            match kind.as_str() {
                "token" => {
                    let token = env(&token_env).with_context(|| {
                        format!("set the token in ${token_env} (never on the command line)")
                    })?;
                    put(&mut input, "token", Some(Value::from(token)));
                }
                "basic" => {
                    let password = env(&password_env).with_context(|| {
                        format!("set the password in ${password_env} (never on the command line)")
                    })?;
                    put(&mut input, "password", Some(Value::from(password)));
                }
                "oauth_app" => {
                    let secret = env(&client_secret_env).with_context(|| {
                        format!(
                            "set the client secret in ${client_secret_env} (never on the command line)"
                        )
                    })?;
                    put(&mut input, "client_secret", Some(Value::from(secret)));
                }
                _ => {}
            }
            ("sources.connect", input, Shape::One, json)
        }
        SourcesAction::Disconnect { connection } => (
            "sources.disconnect",
            json!({ "connection": connection }),
            Shape::One,
            true,
        ),
        SourcesAction::Repos {
            connection,
            query,
            page,
            json,
        } => {
            let mut input = json!({ "connection": connection });
            put(&mut input, "query", query.map(Value::from));
            put(&mut input, "page", page.map(Value::from));
            ("sources.repos", input, Shape::Repos, json)
        }
        SourcesAction::Branches {
            connection,
            repo,
            json,
        } => (
            "sources.branches",
            json!({ "connection": connection, "repo": repo }),
            Shape::Refs,
            json,
        ),
        SourcesAction::Tags {
            connection,
            repo,
            page,
            json,
        } => {
            let mut input = json!({ "connection": connection, "repo": repo });
            put(&mut input, "page", page.map(Value::from));
            ("sources.tags", input, Shape::Refs, json)
        }
        SourcesAction::Tree {
            connection,
            repo,
            git_ref,
            path,
            limit,
            json,
        } => {
            let mut input = json!({ "connection": connection, "repo": repo, "ref": git_ref });
            put(&mut input, "path", path.map(Value::from));
            put(&mut input, "limit", limit.map(Value::from));
            ("sources.tree", input, Shape::Tree, json)
        }
        SourcesAction::Check { resource } => on_resource("sources.check", &resource),
        SourcesAction::HookCreate { resource } => on_resource("sources.hook_create", &resource),
        SourcesAction::HookRotate { resource } => on_resource("sources.hook_rotate", &resource),
        SourcesAction::Uploads { resource } => on_resource("sources.uploads", &resource),
        SourcesAction::Apps => ("sources.apps", json!({}), Shape::One, true),
        SourcesAction::AppRegister {
            host,
            name,
            web_base,
            organization,
        } => {
            let mut input = json!({ "host": host });
            put(&mut input, "name", name.map(Value::from));
            put(&mut input, "web_base", web_base.map(Value::from));
            put(&mut input, "organization", organization.map(Value::from));
            ("sources.app_register", input, Shape::One, true)
        }
        SourcesAction::AppRemove { app } => (
            "sources.app_remove",
            json!({ "app": app }),
            Shape::One,
            true,
        ),
        SourcesAction::Authorize { connection } => (
            "sources.authorize",
            json!({ "connection": connection }),
            Shape::One,
            true,
        ),
        SourcesAction::AcceptHostKey {
            connection,
            fingerprint,
        } => (
            "sources.accept_host_key",
            json!({ "connection": connection, "fingerprint": fingerprint }),
            Shape::One,
            true,
        ),
        SourcesAction::Upload { upload } => (
            "sources.upload_get",
            json!({ "upload": upload }),
            Shape::One,
            true,
        ),
    })
}

fn render(shape: Shape, body: &Value) -> String {
    let cell = |v: &Value| match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    };
    let rows = body.as_array().cloned().unwrap_or_default();
    let lines: Vec<String> = match shape {
        Shape::One => return serde_json::to_string_pretty(body).unwrap_or_default(),
        Shape::Connections => rows
            .iter()
            .map(|c| {
                format!(
                    "{:<30} {:<8} {:<13} {:<16} {}",
                    cell(&c["id"]),
                    cell(&c["host"]),
                    cell(&c["kind"]),
                    cell(&c["status"]),
                    cell(&c["label"])
                )
            })
            .collect(),
        Shape::Repos => rows
            .iter()
            .map(|r| {
                format!(
                    "{:<48} {:<8} {}",
                    format!("{}/{}", cell(&r["owner"]), cell(&r["name"])),
                    if r["private"] == true {
                        "private"
                    } else {
                        "public"
                    },
                    cell(&r["default_branch"])
                )
            })
            .collect(),
        Shape::Refs => rows
            .iter()
            .map(|r| format!("{:<40} {}", cell(&r["name"]), cell(&r["sha"])))
            .collect(),
        Shape::Tree => rows
            .iter()
            .map(|e| {
                format!(
                    "{:<10} {:>10} {}",
                    cell(&e["kind"]),
                    cell(&e["size"]),
                    cell(&e["path"])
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

/// `ever-one sources …`; the exit code.
pub(crate) async fn sources(action: SourcesAction) -> i32 {
    let outcome = async {
        let (name, input, shape, json) = sources_call(action, &|k| std::env::var(k).ok())?;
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Shape, SourcesAction, render, sources_call};

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn subcommands_map_to_actions() {
        let (name, input, _, _) = sources_call(
            SourcesAction::Tree {
                connection: "con_x".into(),
                repo: "acme/shop".into(),
                git_ref: "main".into(),
                path: Some("apps/web".into()),
                limit: None,
                json: false,
            },
            &no_env,
        )
        .unwrap();
        assert_eq!(name, "sources.tree");
        assert_eq!(
            input,
            json!({ "connection": "con_x", "repo": "acme/shop", "ref": "main", "path": "apps/web" })
        );
        let (name, input, _, _) = sources_call(
            SourcesAction::Check {
                resource: "res_x".into(),
            },
            &no_env,
        )
        .unwrap();
        assert_eq!(
            (name, input),
            ("sources.check", json!({ "resource": "res_x" }))
        );
    }

    /// A token comes from the environment, never from an argument; without it the command stops
    /// before asking the platform.
    #[test]
    fn a_token_is_read_from_the_environment() {
        let connect = || SourcesAction::Connect {
            host: "gitlab".into(),
            kind: "token".into(),
            client_id: None,
            client_secret_env: "ONE_SOURCE_CLIENT_SECRET".into(),
            installation: None,
            app: None,
            token_env: "MY_TOKEN".into(),
            user: None,
            password_env: "ONE_SOURCE_PASSWORD".into(),
            label: None,
            base_url: None,
            internal_url: None,
            host_key: None,
            json: false,
        };
        let error = sources_call(connect(), &no_env).unwrap_err();
        assert!(error.to_string().contains("$MY_TOKEN"), "{error}");
        let env = |k: &str| (k == "MY_TOKEN").then(|| "glpat-x".to_owned());
        let (name, input, _, _) = sources_call(connect(), &env).unwrap();
        assert_eq!(name, "sources.connect");
        assert_eq!(input["token"], "glpat-x");
    }

    #[test]
    fn lists_print_as_tables() {
        let text = render(
            Shape::Connections,
            &json!([{ "id": "con_1", "host": "github", "kind": "installation", "status": "ok", "label": "acme" }]),
        );
        assert!(text.contains("con_1") && text.contains("acme"), "{text}");
        assert_eq!(render(Shape::Refs, &json!([])), "(none)");
    }
}
