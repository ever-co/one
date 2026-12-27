//! `ever-one build <resource>`, `ever-one builds list|logs|cancel` and
//! `ever-one registry add|list|login|tags` (spec 032 / H11 decision 35): builds and registries on
//! a running platform, through `/v1/actions` as the API key's account (`ONE_URL`, `ONE_API_KEY`):
//! the same actions the routes under `/v1/builds` and `/v1/registry`, the assistant and MCP run.
//!
//! A registry's password is read from the standard input (`--password-stdin`), never from an
//! argument. Exit codes as the rest of the CLI: 0 done, 1 refused, 2 an error.

use std::io::{Read as _, Write as _};
use std::time::Duration;

use clap::Subcommand;
use serde_json::{Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// A line on the standard output (the CLI's answer).
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// A line on the standard error (a refusal or an error).
macro_rules! say_err {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// `ever-one builds`.
#[derive(Debug, Subcommand)]
pub(crate) enum BuildsAction {
    /// List the workspace's builds, newest first.
    List {
        /// Only this resource's (`res_…`).
        #[arg(long)]
        resource: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a build's log (redacted); `--follow` keeps printing until it ends.
    Logs {
        /// The build (`bld_…`).
        build: String,
        /// Follow a running build.
        #[arg(long)]
        follow: bool,
    },
    /// Stop a build; only that build stops.
    Cancel {
        /// The build (`bld_…`).
        build: String,
    },
}

/// `ever-one registry`.
#[derive(Debug, Subcommand)]
pub(crate) enum RegistryAction {
    /// Add an image registry to the workspace; its password is read from the standard input.
    Add {
        /// A name, unique in the workspace.
        #[arg(long)]
        name: String,
        /// The provider kind (`oci`, …).
        #[arg(long, default_value = "oci")]
        provider: String,
        /// What it is: `generic`, `dockerhub`, `ghcr`, `gitlab`, `quay`, `harbor`, `ecr`, `gar`, `acr`.
        #[arg(long)]
        flavour: String,
        /// The registry's host, with an optional port.
        #[arg(long)]
        endpoint: String,
        /// A repository prefix One pushes under.
        #[arg(long)]
        namespace: Option<String>,
        /// The credential's user name (with `--password-stdin`).
        #[arg(long)]
        username: Option<String>,
        /// Read the credential's password or token from the standard input.
        #[arg(long)]
        password_stdin: bool,
        /// Builds push here unless a resource says otherwise.
        #[arg(long)]
        default_push: bool,
    },
    /// List the workspace's registries.
    List {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Log the local Docker in to the built-in registry with this API key (`docker login`).
    Login,
    /// List a repository's tags in one of the workspace's registries.
    Tags {
        /// The registry (`reg_…`).
        registry: String,
        /// The repository (`team/app`).
        repository: String,
        /// The last tag of the page before.
        #[arg(long)]
        after: Option<String>,
        /// How many tags, at most 1000.
        #[arg(long)]
        limit: Option<u32>,
    },
}

/// Runs `name` with `input`; prints a refusal; the answer when it was done.
async fn call(name: &str, input: &Value) -> Result<Value, i32> {
    match invoke(name, input).await {
        Ok((true, body)) => Ok(body),
        Ok((false, body)) => {
            say_err!("refused: {}", refusal(&body));
            Err(EXIT_REFUSED)
        }
        Err(e) => {
            say_err!("error: {e:#}");
            Err(EXIT_ERROR)
        }
    }
}

fn refusal(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .map_or_else(|| body.to_string(), str::to_owned)
}

fn print_json(value: &Value) {
    say!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}

/// `ever-one build <resource> [--no-cache]`: starts a build of the resource's current commit.
pub(crate) async fn start(resource: &str, no_cache: bool) -> i32 {
    match call(
        "builds.start",
        &json!({ "resource": resource, "no_cache": no_cache }),
    )
    .await
    {
        Ok(answer) => {
            let id = answer["build"]
                .as_str()
                .or_else(|| answer["id"].as_str())
                .unwrap_or_default();
            say!("{id} {}", answer["status"].as_str().unwrap_or("queued"));
            EXIT_OK
        }
        Err(code) => code,
    }
}

/// `ever-one builds …`.
pub(crate) async fn builds(action: BuildsAction) -> i32 {
    match action {
        BuildsAction::List { resource, json } => {
            let input = resource.map_or_else(|| json!({}), |r| json!({ "resource": r }));
            match call("builds.list", &input).await {
                Ok(answer) if json => {
                    print_json(&answer);
                    EXIT_OK
                }
                Ok(answer) => {
                    for b in answer["builds"].as_array().into_iter().flatten() {
                        say!(
                            "{}\t{}\t{}\t{}",
                            b["id"].as_str().unwrap_or_default(),
                            b["status"].as_str().unwrap_or_default(),
                            b["resource_id"].as_str().unwrap_or_default(),
                            b["source"]["commit"]
                                .as_str()
                                .map(|c| c.chars().take(12).collect::<String>())
                                .unwrap_or_default(),
                        );
                    }
                    EXIT_OK
                }
                Err(code) => code,
            }
        }
        BuildsAction::Logs { build, follow } => logs(&build, follow).await,
        BuildsAction::Cancel { build } => {
            match call("builds.cancel", &json!({ "build": build })).await {
                Ok(answer) => {
                    say!(
                        "{build} {}",
                        answer["status"].as_str().unwrap_or("canceled")
                    );
                    EXIT_OK
                }
                Err(code) => code,
            }
        }
    }
}

/// Prints a build's log from the start; with `follow`, keeps reading until the build has ended.
async fn logs(build: &str, follow: bool) -> i32 {
    let mut after = 0_i64;
    loop {
        let answer = match call(
            "builds.logs",
            &json!({ "build": build, "after": after, "limit": 5000 }),
        )
        .await
        {
            Ok(a) => a,
            Err(code) => return code,
        };
        let mut out = std::io::stdout().lock();
        for line in answer["lines"].as_array().into_iter().flatten() {
            let text = line["line"]
                .as_str()
                .or_else(|| line.as_str())
                .unwrap_or_default();
            let _ = writeln!(out, "{text}");
        }
        drop(out);
        let next = answer["next"].as_i64().unwrap_or(after);
        let running = matches!(
            answer["status"].as_str(),
            Some("queued" | "running" | "pending")
        );
        if !follow || (!running && next == after) {
            return EXIT_OK;
        }
        if next == after {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        after = next;
    }
}

/// `ever-one registry …`.
pub(crate) async fn registry(action: RegistryAction) -> i32 {
    match action {
        RegistryAction::Add {
            name,
            provider,
            flavour,
            endpoint,
            namespace,
            username,
            password_stdin,
            default_push,
        } => {
            let mut input = json!({
                "name": name, "provider": provider, "flavour": flavour, "endpoint": endpoint,
                "namespace": namespace, "default_push": default_push,
            });
            if let Some(username) = username {
                if !password_stdin {
                    say_err!("error: a credential's password is read with --password-stdin");
                    return EXIT_ERROR;
                }
                let mut password = String::new();
                if std::io::stdin().read_to_string(&mut password).is_err() {
                    say_err!("error: the password could not be read from the standard input");
                    return EXIT_ERROR;
                }
                input["credential"] =
                    json!({ "username": username, "password": password.trim_end() });
            }
            match call("registry.create", &input).await {
                Ok(answer) => {
                    say!("{}", answer["id"].as_str().unwrap_or_default());
                    EXIT_OK
                }
                Err(code) => code,
            }
        }
        RegistryAction::List { json } => match call("registry.list", &json!({})).await {
            Ok(answer) if json => {
                print_json(&answer);
                EXIT_OK
            }
            Ok(answer) => {
                for r in answer["registries"].as_array().into_iter().flatten() {
                    say!(
                        "{}\t{}\t{}\t{}",
                        r["id"].as_str().unwrap_or_default(),
                        r["name"].as_str().unwrap_or_default(),
                        r["flavour"].as_str().unwrap_or_default(),
                        r["endpoint"].as_str().unwrap_or_default(),
                    );
                }
                EXIT_OK
            }
            Err(code) => code,
        },
        RegistryAction::Login => login().await,
        RegistryAction::Tags {
            registry,
            repository,
            after,
            limit,
        } => {
            let mut input = json!({ "registry": registry, "repository": repository });
            if let Some(after) = after {
                input["after"] = json!(after);
            }
            if let Some(limit) = limit {
                input["limit"] = json!(limit);
            }
            match call("registry.tags", &input).await {
                Ok(answer) => {
                    for tag in answer["tags"].as_array().into_iter().flatten() {
                        say!("{}", tag.as_str().unwrap_or_default());
                    }
                    if let Some(next) = answer["next"].as_str() {
                        say_err!("more: --after {next}");
                    }
                    EXIT_OK
                }
                Err(code) => code,
            }
        }
    }
}

/// `docker login <built-in registry>` with the API key as the password, given on its standard
/// input (never an argument).
async fn login() -> i32 {
    let answer = match call("registry.list", &json!({})).await {
        Ok(a) => a,
        Err(code) => return code,
    };
    let Some(endpoint) = answer["registries"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["flavour"] == "builtin")
        .and_then(|r| r["endpoint"].as_str())
    else {
        say_err!("refused: this installation has no built-in registry");
        return EXIT_REFUSED;
    };
    let Ok(key) = std::env::var("ONE_API_KEY") else {
        say_err!("error: ONE_API_KEY is not set");
        return EXIT_ERROR;
    };
    let child = std::process::Command::new("docker")
        .args([
            "login",
            endpoint,
            "--username",
            "ever-one",
            "--password-stdin",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            say_err!("error: docker could not be run: {e}");
            return EXIT_ERROR;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(key.as_bytes());
    }
    match child.wait() {
        Ok(status) if status.success() => EXIT_OK,
        Ok(_) => EXIT_REFUSED,
        Err(e) => {
            say_err!("error: {e}");
            EXIT_ERROR
        }
    }
}
