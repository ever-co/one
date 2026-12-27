//! `ever-one vars …` (spec 030 / H09 decision 28): variables of a workspace, project,
//! environment or resource on a running platform, through `/v1/actions` as the API key's account
//! (`ONE_URL`, `ONE_API_KEY`) — the same registry the console, the assistant and MCP use. Secret
//! values are never printed (none is ever returned). Exit codes: 0 done, 1 refused, 2 an error.

use std::io::{Read as _, Write as _};

use anyhow::Context as _;
use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// Where the variables are: exactly one of the four.
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct Place {
    /// The workspace's shared variables.
    #[arg(long)]
    workspace: bool,
    /// A project's shared variables (its slug).
    #[arg(long)]
    project: Option<String>,
    /// An environment's variables (`env_…`).
    #[arg(long)]
    environment: Option<String>,
    /// A resource's own variables (`res_…`).
    #[arg(long)]
    resource: Option<String>,
    /// Narrows a workspace or project variable to one environment name (`production`).
    #[arg(long)]
    env_name: Option<String>,
}

impl Place {
    fn input(&self) -> Map<String, Value> {
        let mut map = Map::new();
        if self.workspace {
            map.insert("workspace".into(), Value::Bool(true));
        }
        for (key, value) in [
            ("project", &self.project),
            ("environment", &self.environment),
            ("resource", &self.resource),
            ("environment_name", &self.env_name),
        ] {
            if let Some(v) = value {
                map.insert(key.into(), Value::String(v.clone()));
            }
        }
        map
    }
}

/// `ever-one vars set`.
#[derive(Debug, Clone, Default, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one of the variable's own (spec 030 decision 7)"
)]
pub(crate) struct SetArgs {
    #[command(flatten)]
    place: Place,
    /// `[A-Za-z_][A-Za-z0-9_]*`.
    name: String,
    /// The value; omit with `--stdin` to read it from standard input (keeps a secret out of
    /// the shell's history).
    value: Option<String>,
    /// Read the value from standard input.
    #[arg(long)]
    stdin: bool,
    /// Keep it as a secret (never shown again); with `--mount`, a secret file.
    #[arg(long)]
    secret: bool,
    /// Make the value once from a generator: a type (`password`, `hex`, `base64`, `uuid`,
    /// `ulid`, `keypair`) or its JSON (`{"type":"password","length":48}`).
    #[arg(long, conflicts_with_all = ["value", "stdin", "mount"])]
    generate: Option<String>,
    /// Mount the value as a file at this absolute path (the value is its content).
    #[arg(long)]
    mount: Option<String>,
    /// A mounted file's mode, as octal text (`0444` by default).
    #[arg(long, requires = "mount")]
    mode: Option<String>,
    /// Expand `${{ }}` inside a mounted file's content.
    #[arg(long, requires = "mount")]
    render: bool,
    /// `runtime` (default), `build` or `both`.
    #[arg(long)]
    phase: Option<String>,
    /// A shared variable every resource receives without referencing it.
    #[arg(long)]
    inherit: bool,
    /// Keep `${{ }}` as text.
    #[arg(long)]
    literal: bool,
    /// A release is refused while it has no value.
    #[arg(long)]
    required: bool,
    /// A multi-line value.
    #[arg(long)]
    multiline: bool,
    /// Where a secret is kept (default: the project's backend).
    #[arg(long)]
    backend: Option<String>,
    /// A note for people.
    #[arg(long)]
    description: Option<String>,
    /// Allow changing an existing variable's kind.
    #[arg(long)]
    replace: bool,
    /// Print the JSON.
    #[arg(long)]
    json: bool,
}

/// `ever-one vars`.
#[derive(Debug, Subcommand)]
pub(crate) enum VarsAction {
    /// List the variables of a place (secret values show as `<set>`).
    List {
        #[command(flatten)]
        place: Place,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set a variable: plain, secret (write-only), a `${{ }}` reference, a generated value
    /// (`--generate`) or a mounted file (`--mount`).
    Set(Box<SetArgs>),
    /// Remove a variable by id (`var_…`).
    Unset {
        /// The variable's id.
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Make a generated variable's value anew (and its public key or password sibling).
    Rotate {
        /// The variable's id (`var_…`).
        id: String,
        /// The variable's name, typed to confirm.
        #[arg(long)]
        confirm: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what a resource receives: names, sources, plain values (`<set>` for secrets).
    Resolve {
        /// The resource's id (`res_…`).
        resource: String,
        /// The build's configuration instead of the runtime's.
        #[arg(long)]
        build: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Import a `.env` file into a place: a dry run that says what each entry would do, unless
    /// `--apply`. Names that look like secrets become secrets; no value is printed.
    Import {
        #[command(flatten)]
        place: Place,
        /// The `.env` file (`-` reads standard input).
        file: String,
        /// Make the changes.
        #[arg(long)]
        apply: bool,
        /// Replace `${VAR}` and `$VAR` with earlier entries of the same file.
        #[arg(long)]
        expand: bool,
        /// A name to import as a secret whatever it looks like (repeatable).
        #[arg(long = "secret", value_name = "NAME")]
        secret: Vec<String>,
        /// A name to import as a plain value whatever it looks like (repeatable).
        #[arg(long = "plain", value_name = "NAME")]
        plain: Vec<String>,
        /// A name to leave out (repeatable).
        #[arg(long = "skip", value_name = "NAME")]
        skip: Vec<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Export what a resource receives as `.env` text: names and plain values. Secret values
    /// are never part of it (the console exports them, for those who may).
    Export {
        /// The resource's id (`res_…`).
        resource: String,
        /// `env` (the default) or `json`.
        #[arg(long)]
        format: Option<String>,
        /// The build's configuration instead of the runtime's.
        #[arg(long)]
        build: bool,
        /// Print the whole answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change a resource's settings: predefined `EVER_ONE_*` values, what a change does.
    Settings {
        /// The resource's id (`res_…`).
        resource: String,
        /// `true` or `false`.
        #[arg(long)]
        predefined: Option<bool>,
        /// `notify`, `redeploy` or `restart`.
        #[arg(long)]
        config_change: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ever-one secrets`.
#[derive(Debug, Subcommand)]
pub(crate) enum SecretsAction {
    /// List the external secret managers bound to the workspace, and those that can be bound.
    Bindings {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Bind an external secret manager, or change the binding with this label.
    Bind {
        /// The binding's label: written in `${{ ext:<label>/<path>#<key> }}`.
        label: String,
        /// The secret manager (`openbao`, …); required for a new binding.
        #[arg(long)]
        backend: Option<String>,
        /// The manager's settings as JSON (`{"addr":"https://bao.example:8200","mount":"secret"}`).
        #[arg(long)]
        config: Option<String>,
        /// Read the credential (a token) from standard input; it is never shown again.
        #[arg(long)]
        credential_stdin: bool,
        /// Where keys may be read, repeatable: `<project slug>` for every environment of a
        /// project, or `<project slug>=<env_…>,<env_…>`. Replaces the binding's assignments.
        #[arg(long = "assign")]
        assign: Vec<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a binding (by label or id) and its credential.
    Unbind {
        /// The binding's label or id (`sbd_…`).
        binding: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the key names under a path of a bound secret manager (never values).
    Keys {
        /// The binding's label or id (`sbd_…`).
        binding: String,
        /// The path in the secret manager.
        path: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Variables,
    Config,
    One,
    Bindings,
    Keys,
    Import,
    Export,
}

fn secrets_call(
    action: SecretsAction,
    stdin: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        SecretsAction::Bindings { json } => ("secrets.bindings", json!({}), Shape::Bindings, json),
        SecretsAction::Bind {
            label,
            backend,
            config,
            credential_stdin,
            assign,
            json,
        } => {
            let mut input = Map::new();
            input.insert("label".into(), Value::String(label));
            if let Some(backend) = backend {
                input.insert("backend".into(), Value::String(backend));
            }
            if let Some(config) = config {
                let config: Value = serde_json::from_str(&config)
                    .context("`--config` is the manager's settings as a JSON object")?;
                input.insert("config".into(), config);
            }
            if credential_stdin {
                let credential = stdin()?.trim_end_matches(['\r', '\n']).to_owned();
                input.insert("credential".into(), Value::String(credential));
            }
            if !assign.is_empty() {
                let assignments: Vec<Value> = assign
                    .iter()
                    .map(|a| {
                        let (project, environments) = a.split_once('=').unwrap_or((a.as_str(), ""));
                        let environments: Vec<&str> =
                            environments.split(',').filter(|e| !e.is_empty()).collect();
                        json!({ "project": project, "environments": environments })
                    })
                    .collect();
                input.insert("assignments".into(), Value::Array(assignments));
            }
            ("secrets.bind", Value::Object(input), Shape::One, json)
        }
        SecretsAction::Unbind { binding, json } => (
            "secrets.unbind",
            json!({ "binding": binding }),
            Shape::One,
            json,
        ),
        SecretsAction::Keys {
            binding,
            path,
            json,
        } => (
            "secrets.keys",
            json!({ "binding": binding, "path": path }),
            Shape::Keys,
            json,
        ),
    })
}

/// The `variables.set` input of `ever-one vars set`.
fn set_input(
    args: SetArgs,
    stdin: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<Value> {
    let SetArgs {
        place,
        name,
        value,
        stdin: from_stdin,
        secret,
        generate,
        mount,
        mode,
        render,
        phase,
        inherit,
        literal,
        required,
        multiline,
        backend,
        description,
        replace,
        json: _,
    } = args;
    let value = match (value, from_stdin) {
        (Some(_), true) => anyhow::bail!("give the value or `--stdin`, not both"),
        (Some(v), false) => Some(v),
        // A file's content is taken as it is; a value loses the line end a shell adds.
        (None, true) if mount.is_some() => Some(stdin()?),
        (None, true) => Some(stdin()?.trim_end_matches(['\r', '\n']).to_owned()),
        (None, false) => None,
    };
    let mut input = place.input();
    input.insert("name".into(), Value::String(name));
    if let Some(v) = value {
        input.insert("value".into(), Value::String(v));
    }
    if let Some(generator) = generate {
        let generator = if generator.trim_start().starts_with('{') {
            serde_json::from_str::<Value>(&generator)
                .context("`--generate` is a generator's type or its JSON")?
        } else {
            json!({ "type": generator })
        };
        input.insert("generator".into(), generator);
    }
    if let Some(path) = mount {
        let mut file = Map::new();
        file.insert("mount_path".into(), Value::String(path));
        if let Some(mode) = mode {
            file.insert("mode".into(), Value::String(mode));
        }
        if render {
            file.insert("render".into(), Value::Bool(true));
        }
        if secret {
            file.insert("secret".into(), Value::Bool(true));
        }
        input.insert("file".into(), Value::Object(file));
    } else if secret {
        input.insert("kind".into(), Value::from("secret"));
    }
    for (key, flag) in [
        ("inherit", inherit),
        ("literal", literal),
        ("required", required),
        ("multiline", multiline),
        ("replace", replace),
    ] {
        if flag {
            input.insert(key.into(), Value::Bool(true));
        }
    }
    for (key, text) in [
        ("phase", phase),
        ("backend", backend),
        ("description", description),
    ] {
        if let Some(t) = text {
            input.insert(key.into(), Value::String(t));
        }
    }
    Ok(Value::Object(input))
}

fn call(
    action: VarsAction,
    stdin: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        VarsAction::List { place, json } => (
            "variables.list",
            Value::Object(place.input()),
            Shape::Variables,
            json,
        ),
        VarsAction::Set(args) => {
            let json = args.json;
            ("variables.set", set_input(*args, stdin)?, Shape::One, json)
        }
        VarsAction::Unset { id, json } => {
            ("variables.unset", json!({ "id": id }), Shape::One, json)
        }
        VarsAction::Rotate { id, confirm, json } => (
            "variables.rotate",
            json!({ "id": id, "confirm": confirm }),
            Shape::One,
            json,
        ),
        VarsAction::Resolve {
            resource,
            build,
            json,
        } => (
            "variables.resolve",
            json!({ "resource": resource, "phase": if build { "build" } else { "runtime" } }),
            Shape::Config,
            json,
        ),
        VarsAction::Import {
            place,
            file,
            apply,
            expand,
            secret,
            plain,
            skip,
            json,
        } => {
            let text = if file == "-" {
                stdin()?
            } else {
                std::fs::read_to_string(&file).with_context(|| format!("read `{file}`"))?
            };
            let mut input = place.input();
            input.insert("text".into(), Value::String(text));
            for (key, flag) in [("apply", apply), ("expand", expand)] {
                if flag {
                    input.insert(key.into(), Value::Bool(true));
                }
            }
            for (key, names) in [("secret", secret), ("plain", plain), ("skip", skip)] {
                if !names.is_empty() {
                    input.insert(key.into(), json!(names));
                }
            }
            (
                "variables.import",
                Value::Object(input),
                Shape::Import,
                json,
            )
        }
        VarsAction::Export {
            resource,
            format,
            build,
            json,
        } => {
            let mut input =
                json!({ "resource": resource, "phase": if build { "build" } else { "runtime" } });
            if let Some(format) = format {
                input["format"] = Value::String(format);
            }
            ("variables.export", input, Shape::Export, json)
        }
        VarsAction::Settings {
            resource,
            predefined,
            config_change,
            json,
        } => {
            let mut input = json!({ "resource": resource });
            if let Some(p) = predefined {
                input["predefined"] = Value::Bool(p);
            }
            if let Some(c) = config_change {
                input["config_change"] = Value::String(c);
            }
            ("variables.settings", input, Shape::One, json)
        }
    })
}

fn cell(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    }
}

/// What an import did or would do: one line per entry, the unreadable lines, the warnings, and a
/// summary that says whether anything changed.
fn render_import(body: &Value) -> Vec<String> {
    let mut lines: Vec<String> = body["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let reason = e["reason"]
                .as_str()
                .map(|r| format!("  ({r})"))
                .unwrap_or_default();
            format!(
                "{:<10} {:<10} {}{reason}",
                cell(&e["action"]),
                cell(&e["kind"]),
                cell(&e["name"])
            )
        })
        .collect();
    for e in body["errors"].as_array().into_iter().flatten() {
        lines.push(format!("line {}: {}", e["line"], cell(&e["message"])));
    }
    for w in body["warnings"].as_array().into_iter().flatten() {
        lines.push(format!("warning: {}", cell(w)));
    }
    let counts: Vec<String> = body["summary"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(action, n)| format!("{n} {action}"))
        .collect();
    lines.push(format!(
        "{}: {}",
        if body["applied"] == true {
            "imported"
        } else {
            "dry run (nothing changed; `--apply` makes the changes)"
        },
        if counts.is_empty() {
            "nothing to import".to_owned()
        } else {
            counts.join(", ")
        }
    ));
    lines
}

fn render(shape: Shape, body: &Value) -> String {
    let lines: Vec<String> = match shape {
        Shape::One => return serde_json::to_string_pretty(body).unwrap_or_default(),
        // The `.env` text as it is; the JSON form has no text.
        Shape::Export => {
            return body["text"].as_str().map_or_else(
                || serde_json::to_string_pretty(&body["variables"]).unwrap_or_default(),
                |text| text.trim_end().to_owned(),
            );
        }
        Shape::Import => render_import(body),
        Shape::Bindings => body["bindings"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|b| {
                format!(
                    "{:<24} {:<12} {:<8} {}",
                    cell(&b["label"]),
                    cell(&b["backend"]),
                    if b["credential"] == true {
                        "<set>"
                    } else {
                        "-"
                    },
                    cell(&b["id"])
                )
            })
            .collect(),
        Shape::Keys => body["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .map(cell)
            .collect(),
        Shape::Variables => body
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                let place = match (&v["environment_name"], v["scope"].as_str()) {
                    (Value::String(e), Some(s)) => format!("{s}@{e}"),
                    (_, Some(s)) => s.to_owned(),
                    _ => "-".to_owned(),
                };
                let value = if v["kind"] == "file" {
                    format!("→ {}", cell(&v["file"]["mount_path"]))
                } else if v["secret"] == true {
                    "<set>".to_owned()
                } else {
                    cell(&v["value"])
                };
                format!(
                    "{:<32} {:<10} {:<20} {:<8} {} {}",
                    cell(&v["name"]),
                    cell(&v["kind"]),
                    place,
                    cell(&v["phase"]),
                    value.lines().next().unwrap_or_default(),
                    cell(&v["id"])
                )
            })
            .collect(),
        Shape::Config => body["env"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                format!(
                    "{:<32} {:<12} {}",
                    cell(&v["name"]),
                    cell(&v["source"]["scope"]),
                    cell(&v["value"]).lines().next().unwrap_or_default()
                )
            })
            .chain(body["files"].as_array().into_iter().flatten().map(|f| {
                format!(
                    "{:<32} {:<12} → {}",
                    cell(&f["name"]),
                    cell(&f["source"]["scope"]),
                    cell(&f["mount_path"])
                )
            }))
            .collect(),
    };
    if lines.is_empty() {
        "(none)".to_owned()
    } else {
        lines.join("\n")
    }
}

/// `ever-one vars …`; the exit code.
pub(crate) async fn vars(action: VarsAction) -> i32 {
    let outcome = async {
        let (name, input, shape, json) = call(action, || {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("read the value from standard input")?;
            Ok(text)
        })?;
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
            // An import that could not set every entry did not do what was asked.
            if shape == Shape::Import && body["summary"]["failed"].as_u64().unwrap_or(0) > 0 {
                EXIT_REFUSED
            } else {
                EXIT_OK
            }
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

/// `ever-one secrets …`; the exit code.
pub(crate) async fn secrets(action: SecretsAction) -> i32 {
    let outcome = async {
        let (name, input, shape, json) = secrets_call(action, || {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("read the credential from standard input")?;
            Ok(text)
        })?;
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

    use super::{Place, SetArgs, Shape, VarsAction, call, render};

    #[test]
    fn subcommands_map_to_actions() {
        let (name, input, shape, _) = call(
            VarsAction::Set(Box::new(SetArgs {
                place: Place {
                    project: Some("shop".into()),
                    env_name: Some("production".into()),
                    ..Place::default()
                },
                name: "STRIPE_KEY".into(),
                stdin: true,
                secret: true,
                ..SetArgs::default()
            })),
            || Ok("sk_test_x\n".into()),
        )
        .unwrap();
        assert_eq!(name, "variables.set");
        assert_eq!(shape, Shape::One);
        assert_eq!(
            input,
            json!({ "project": "shop", "environment_name": "production", "name": "STRIPE_KEY",
                    "value": "sk_test_x", "kind": "secret" })
        );
        let (name, input, _, _) = call(
            VarsAction::Resolve {
                resource: "res_x".into(),
                build: true,
                json: false,
            },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(name, "variables.resolve");
        assert_eq!(input, json!({ "resource": "res_x", "phase": "build" }));
    }

    /// `--generate` takes a type or a generator's JSON; `--mount` makes the value a file, taken
    /// from standard input as it is, and `--secret` then means a secret file.
    #[test]
    fn generators_and_files_map_to_their_inputs() {
        let set = |generate: Option<&str>, mount: Option<&str>, secret: bool| {
            VarsAction::Set(Box::new(SetArgs {
                place: Place {
                    resource: Some("res_x".into()),
                    ..Place::default()
                },
                name: "NAME".into(),
                stdin: mount.is_some(),
                secret,
                generate: generate.map(str::to_owned),
                mount: mount.map(str::to_owned),
                mode: mount.map(|_| "0400".to_owned()),
                ..SetArgs::default()
            }))
        };
        let (_, input, _, _) = call(set(Some("password"), None, false), || unreachable!()).unwrap();
        assert_eq!(
            input,
            json!({ "resource": "res_x", "name": "NAME", "generator": { "type": "password" } })
        );
        let (_, input, _, _) = call(
            set(Some(r#"{"type":"hex","bytes":16}"#), None, false),
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(input["generator"], json!({ "type": "hex", "bytes": 16 }));
        assert!(call(set(Some("{not json"), None, false), || unreachable!()).is_err());
        let (_, input, _, _) = call(set(None, Some("/run/secrets/key.pem"), true), || {
            Ok("line 1\nline 2\n".into())
        })
        .unwrap();
        assert_eq!(
            input,
            json!({ "resource": "res_x", "name": "NAME", "value": "line 1\nline 2\n",
                    "file": { "mount_path": "/run/secrets/key.pem", "mode": "0400", "secret": true } })
        );
        let (name, input, _, _) = call(
            VarsAction::Rotate {
                id: "var_x".into(),
                confirm: "NAME".into(),
                json: false,
            },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(name, "variables.rotate");
        assert_eq!(input, json!({ "id": "var_x", "confirm": "NAME" }));
        let listed = render(
            Shape::Variables,
            &json!([{ "name": "CONF", "kind": "file", "scope": "resource", "phase": "runtime",
                      "secret": false, "id": "var_2", "file": { "mount_path": "/etc/app.conf" } }]),
        );
        assert!(listed.contains("→ /etc/app.conf"), "{listed}");
    }

    /// `ever-one secrets`: a binding's credential comes from standard input, assignments are
    /// `project` or `project=env,env`, and listings never print one.
    #[test]
    fn bindings_map_to_their_actions() {
        use super::{SecretsAction, secrets_call};
        let (name, input, shape, _) = secrets_call(
            SecretsAction::Bind {
                label: "acme-bao".into(),
                backend: Some("openbao".into()),
                config: Some(r#"{"addr":"https://bao.example:8200","mount":"kv"}"#.into()),
                credential_stdin: true,
                assign: vec!["shop".into(), "pay=env_1,env_2".into()],
                json: false,
            },
            || Ok("hvs.token\n".into()),
        )
        .unwrap();
        assert_eq!(name, "secrets.bind");
        assert_eq!(shape, Shape::One);
        assert_eq!(
            input,
            json!({ "label": "acme-bao", "backend": "openbao",
                    "config": { "addr": "https://bao.example:8200", "mount": "kv" },
                    "credential": "hvs.token",
                    "assignments": [
                        { "project": "shop", "environments": [] },
                        { "project": "pay", "environments": ["env_1", "env_2"] }
                    ] })
        );
        assert!(
            secrets_call(
                SecretsAction::Bind {
                    label: "x".into(),
                    backend: None,
                    config: Some("{not json".into()),
                    credential_stdin: false,
                    assign: Vec::new(),
                    json: false,
                },
                || unreachable!(),
            )
            .is_err()
        );
        let (name, input, shape, _) = secrets_call(
            SecretsAction::Keys {
                binding: "acme-bao".into(),
                path: "shop/prod".into(),
                json: false,
            },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!((name, shape), ("secrets.keys", Shape::Keys));
        assert_eq!(input, json!({ "binding": "acme-bao", "path": "shop/prod" }));
        let listed = render(
            Shape::Bindings,
            &json!({ "bindings": [{ "label": "acme-bao", "backend": "openbao",
                                     "credential": true, "id": "sbd_1" }] }),
        );
        assert!(
            listed.contains("<set>") && listed.contains("acme-bao"),
            "{listed}"
        );
        assert_eq!(render(Shape::Keys, &json!({ "keys": ["a", "b"] })), "a\nb");
    }

    /// `vars import` reads the file (or standard input), is a dry run unless `--apply`, and
    /// prints what each entry does; `vars export` prints the `.env` text as it is.
    #[test]
    fn import_and_export_map_to_their_actions() {
        let import = |apply: bool| VarsAction::Import {
            place: Place {
                resource: Some("res_x".into()),
                ..Place::default()
            },
            file: "-".into(),
            apply,
            expand: false,
            secret: vec!["A".into()],
            plain: Vec::new(),
            skip: vec!["B".into()],
            json: false,
        };
        let (name, input, shape, _) = call(import(false), || Ok("A=1\nB=2\n".into())).unwrap();
        assert_eq!((name, shape), ("variables.import", Shape::Import));
        assert_eq!(
            input,
            json!({ "resource": "res_x", "text": "A=1\nB=2\n", "secret": ["A"], "skip": ["B"] })
        );
        let (_, input, _, _) = call(import(true), || Ok("A=1\n".into())).unwrap();
        assert_eq!(input["apply"], true);
        let missing = VarsAction::Import {
            place: Place::default(),
            file: "no/such/file.env".into(),
            apply: false,
            expand: false,
            secret: Vec::new(),
            plain: Vec::new(),
            skip: Vec::new(),
            json: false,
        };
        assert!(call(missing, || unreachable!()).is_err());
        let report = render(
            Shape::Import,
            &json!({ "applied": false, "summary": { "create": 1, "conflict": 1 },
                     "entries": [
                        { "name": "A", "line": 1, "action": "create", "kind": "secret" },
                        { "name": "S", "line": 2, "action": "conflict", "kind": "plain",
                          "reason": "it is a secret of the project" }
                     ],
                     "errors": [{ "line": 3, "message": "not `KEY=value`" }] }),
        );
        assert!(report.contains("create     secret     A"), "{report}");
        assert!(
            report.contains("conflict   plain      S  (it is a secret of the project)"),
            "{report}"
        );
        assert!(report.contains("line 3: not `KEY=value`"), "{report}");
        assert!(
            report.ends_with("1 conflict, 1 create") && report.contains("dry run"),
            "{report}"
        );

        let (name, input, shape, _) = call(
            VarsAction::Export {
                resource: "res_x".into(),
                format: Some("json".into()),
                build: true,
                json: false,
            },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!((name, shape), ("variables.export", Shape::Export));
        assert_eq!(
            input,
            json!({ "resource": "res_x", "phase": "build", "format": "json" })
        );
        assert_eq!(
            render(
                Shape::Export,
                &json!({ "text": "A=1\n# B is a secret (not exported)\n" })
            ),
            "A=1\n# B is a secret (not exported)"
        );
    }

    #[test]
    fn secrets_print_as_set() {
        let listed = render(
            Shape::Variables,
            &json!([{ "name": "TOKEN", "kind": "secret", "scope": "resource", "phase": "runtime",
                      "secret": true, "id": "var_1" }]),
        );
        assert!(listed.contains("<set>"), "{listed}");
    }
}
