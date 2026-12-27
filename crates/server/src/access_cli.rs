//! `ever-one access …`, `ever-one approvals …` and `ever-one audit …` (spec 044 / H23 §3.6): access
//! control and the audit log on a running platform, through `/v1/actions` as the API key's account
//! (`ONE_URL`, `ONE_API_KEY`): the same actions the routes under `/v1/teams/{team}`, the console,
//! the assistant and MCP run.
//!
//! - `access check <permission>` explains a decision (decision 28): the role or binding that
//!   allows it, or what is missing and who holds it.
//! - `access bindings|bind|unbind` read and change the team's role bindings.
//! - `access groups …`, `access service-accounts …` and `access tokens …` manage groups, service
//!   accounts (CI identities) and their deploy tokens; a new or rolled token's key is printed once.
//! - `audit list` reads the log a page at a time; `audit export` takes it out as JSON lines or CSV.
//! - `approvals list|get|approve|reject|cancel|override` and `approvals rules get|set|delete|override`
//!   read and decide approval requests and set environments' rules.
//!
//! Output is a short table (lists), a sentence (`check`) or the object's JSON; `--json` prints the
//! action's JSON as it is. Exit codes as the rest of the CLI: 0 done, 1 refused, 2 an error.
//! `access check`: 0 allowed, 1 not allowed (or refused).

use std::io::Write as _;

use anyhow::{Context as _, bail};
use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// One object of the team: at most one of these.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct Object {
    /// A project's id.
    #[arg(long)]
    project: Option<String>,
    /// An environment's id.
    #[arg(long)]
    environment: Option<String>,
    /// A resource's id.
    #[arg(long)]
    resource: Option<String>,
    /// A compute target's id.
    #[arg(long)]
    target: Option<String>,
}

impl Object {
    /// The scope as the actions take it; `None` when no object was named.
    fn scope(self) -> anyhow::Result<Option<Value>> {
        let named: Vec<(&str, String)> = [
            ("project", self.project),
            ("environment", self.environment),
            ("resource", self.resource),
            ("target", self.target),
        ]
        .into_iter()
        .filter_map(|(key, id)| id.map(|id| (key, id)))
        .collect();
        match named.as_slice() {
            [] => Ok(None),
            [(key, id)] => {
                let mut scope = Map::new();
                scope.insert((*key).to_owned(), Value::String(id.clone()));
                Ok(Some(Value::Object(scope)))
            }
            _ => bail!("name one of --project, --environment, --resource and --target"),
        }
    }
}

/// `ever-one access`.
#[derive(Debug, Subcommand)]
pub(crate) enum AccessAction {
    /// Explain whether an account (you, unless --account or --service-account) holds a permission
    /// on the workspace or one object: the role or binding that allows it, or who holds what is
    /// missing. Exit code 0 when it is allowed, 1 when it is not.
    Check {
        /// The permission (`deployments:create`).
        permission: String,
        /// Ask about this member; asking about anyone else takes `access:read`.
        #[arg(long, conflicts_with = "service_account")]
        account: Option<String>,
        /// Ask about this service account (name or id).
        #[arg(long)]
        service_account: Option<String>,
        #[command(flatten)]
        on: Object,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the team's role bindings, or one subject's.
    Bindings {
        /// An account, service account or group id.
        #[arg(long)]
        subject: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Bind a preset, a level or a custom role to a member, a service account or a group, on the
    /// workspace or one object. You grant only what you hold there yourself.
    Bind {
        /// A member's account id.
        #[arg(long)]
        account: Option<String>,
        /// A service account's name or id.
        #[arg(long)]
        service_account: Option<String>,
        /// A group's id.
        #[arg(long)]
        group: Option<String>,
        /// A preset: `viewer`, `developer`, `deployer`, `operator`, `admin`, `app-operator` or
        /// `app-user`.
        #[arg(long)]
        preset: Option<String>,
        /// A level: `view`, `view-sensitive`, `deploy`, `write`, `delete` or `admin`.
        #[arg(long)]
        level: Option<String>,
        /// A custom role's name.
        #[arg(long)]
        role: Option<String>,
        /// The whole workspace.
        #[arg(long)]
        workspace: bool,
        #[command(flatten)]
        on: Object,
        /// A condition, as JSON.
        #[arg(long)]
        condition: Option<String>,
        /// Until when (RFC 3339).
        #[arg(long)]
        expires_at: Option<String>,
    },
    /// Remove a role binding.
    Unbind {
        /// The binding's id (`rb_…`).
        id: String,
    },
    /// The team's groups.
    Groups {
        #[command(subcommand)]
        action: GroupsAction,
    },
    /// The team's service accounts (CI identities).
    ServiceAccounts {
        #[command(subcommand)]
        action: ServiceAccountsAction,
    },
    /// A service account's deploy tokens.
    Tokens {
        #[command(subcommand)]
        action: TokensAction,
    },
}

/// `ever-one access groups`.
#[derive(Debug, Subcommand)]
pub(crate) enum GroupsAction {
    /// List the groups.
    List {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a group.
    Create {
        /// Its name (lowercase letters, digits and dashes).
        name: String,
        /// What it is for.
        #[arg(long)]
        description: Option<String>,
        /// The identity provider's group whose members join it at sign-in.
        #[arg(long)]
        sso_group: Option<String>,
    },
    /// Delete a group: its bindings go with it.
    Delete {
        /// The group's id or name.
        group: String,
    },
    /// Put a member or a service account in a group.
    Add {
        /// The group's id or name.
        group: String,
        /// A member's account id.
        #[arg(
            long,
            conflicts_with = "service_account",
            required_unless_present = "service_account"
        )]
        account: Option<String>,
        /// A service account's name or id.
        #[arg(long)]
        service_account: Option<String>,
    },
    /// Take someone out of a group.
    Remove {
        /// The group's id or name.
        group: String,
        /// The account's id.
        account: String,
    },
}

/// `ever-one access service-accounts`.
#[derive(Debug, Subcommand)]
pub(crate) enum ServiceAccountsAction {
    /// List the service accounts.
    List {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a service account: a guest of the team whose rights come only from bindings.
    Create {
        /// Its name.
        name: String,
    },
    /// Delete a service account: its tokens stop working and its bindings go.
    Delete {
        /// Its name or id.
        name: String,
    },
}

/// `ever-one access tokens`.
#[derive(Debug, Subcommand)]
pub(crate) enum TokensAction {
    /// List a service account's live deploy tokens.
    List {
        /// The service account's name or id.
        service_account: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a deploy token (`oned_…`); its key is printed once.
    Create {
        /// The service account's name or id.
        service_account: String,
        /// The token's name.
        #[arg(long)]
        name: String,
        /// Days until it expires (1 to 730).
        #[arg(long)]
        expires_in_days: Option<i64>,
    },
    /// Pause a token: it answers 401 until resumed.
    Pause {
        /// The service account's name or id.
        service_account: String,
        /// The token's id.
        token: String,
    },
    /// Resume a paused token.
    Resume {
        /// The service account's name or id.
        service_account: String,
        /// The token's id.
        token: String,
    },
    /// Roll a token to a new secret, printed once; the old one works for the overlap.
    Roll {
        /// The service account's name or id.
        service_account: String,
        /// The token's id.
        token: String,
        /// Minutes the old secret keeps working.
        #[arg(long)]
        overlap_minutes: Option<i64>,
    },
    /// Revoke a token for good.
    Revoke {
        /// The service account's name or id.
        service_account: String,
        /// The token's id.
        token: String,
    },
}

/// What the log is filtered by.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct AuditFilter {
    /// An account id, or `system`.
    #[arg(long)]
    actor: Option<String>,
    /// A prefix of the action (`access.`, `deployments.deploy`).
    #[arg(long)]
    action: Option<String>,
    /// A project's id.
    #[arg(long)]
    project: Option<String>,
    /// An environment's id.
    #[arg(long)]
    environment: Option<String>,
    /// A resource's id.
    #[arg(long)]
    resource: Option<String>,
    /// Where it came from: `console`, `api`, `cli`, `mcp`, `assistant`, `webhook`, `platform`,
    /// `system` or `schedule`.
    #[arg(long)]
    source: Option<String>,
    /// From this time (RFC 3339).
    #[arg(long)]
    from: Option<String>,
    /// Until this time (RFC 3339).
    #[arg(long)]
    to: Option<String>,
}

impl AuditFilter {
    fn input(self) -> Map<String, Value> {
        let mut input = Map::new();
        for (key, value) in [
            ("actor", self.actor),
            ("action", self.action),
            ("project", self.project),
            ("environment", self.environment),
            ("resource", self.resource),
            ("source", self.source),
            ("from", self.from),
            ("to", self.to),
        ] {
            if let Some(value) = value {
                input.insert(key.into(), Value::String(value));
            }
        }
        input
    }
}

/// `ever-one audit`.
#[derive(Debug, Subcommand)]
pub(crate) enum AuditAction {
    /// Read the team's audit log, newest first, a page at a time.
    List {
        #[command(flatten)]
        filter: AuditFilter,
        /// Entries before this id (the `next` of the previous page).
        #[arg(long)]
        before: Option<String>,
        /// How many (at most 100).
        #[arg(long)]
        limit: Option<i64>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Take the log out, oldest first, as JSON lines or CSV; prints the rows, and the id to pass
    /// as `--after` for the next part on standard error.
    Export {
        #[command(flatten)]
        filter: AuditFilter,
        /// `jsonl` (the default) or `csv`.
        #[arg(long)]
        format: Option<String>,
        /// Entries after this id.
        #[arg(long)]
        after: Option<String>,
        /// How many rows.
        #[arg(long)]
        limit: Option<i64>,
    },
}

/// How an answer is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// The JSON as it is.
    Json,
    /// `because`, with the exit code following `allowed`.
    Check,
    /// A table with these columns: (heading, field, width).
    Table(&'static [(&'static str, &'static str, usize)]),
    /// A table of `entries`.
    Entries,
    /// `content`, with `next` on standard error.
    Content,
}

const BINDINGS: &[(&str, &str, usize)] = &[
    ("ID", "id", 31),
    ("SUBJECT", "subject", 36),
    ("GRANT", "grant", 22),
    ("SCOPE", "scope", 40),
    ("SOURCE", "source", 0),
];
const GROUPS: &[(&str, &str, usize)] = &[
    ("ID", "id", 31),
    ("NAME", "name", 24),
    ("MEMBERS", "member_count", 8),
    ("SSO GROUP", "sso_group", 0),
];
const SERVICE_ACCOUNTS: &[(&str, &str, usize)] = &[
    ("ID", "id", 31),
    ("NAME", "name", 32),
    ("TOKENS", "tokens", 0),
];
const TOKENS: &[(&str, &str, usize)] = &[
    ("ID", "id", 31),
    ("NAME", "name", 24),
    ("PREFIX", "prefix", 16),
    ("EXPIRES", "expires_at", 22),
    ("PAUSED", "paused_at", 0),
];

fn json_or(json: bool, shape: Shape) -> Shape {
    if json { Shape::Json } else { shape }
}

/// The action an `access` subcommand runs: `(name, input, shape)`.
fn access_call(action: AccessAction) -> anyhow::Result<(&'static str, Value, Shape)> {
    Ok(match action {
        AccessAction::Check {
            permission,
            account,
            service_account,
            on,
            json,
        } => {
            let mut input = Map::new();
            input.insert("permission".into(), Value::String(permission));
            if let Some(account) = account {
                input.insert("subject".into(), json!({ "account": account }));
            } else if let Some(name) = service_account {
                input.insert("subject".into(), json!({ "service_account": name }));
            }
            if let Some(scope) = on.scope()? {
                input.insert("scope".into(), scope);
            }
            (
                "access.check",
                Value::Object(input),
                json_or(json, Shape::Check),
            )
        }
        AccessAction::Bindings { subject, json } => (
            "access.bindings.list",
            subject.map_or_else(|| json!({}), |s| json!({ "subject": s })),
            json_or(json, Shape::Table(BINDINGS)),
        ),
        AccessAction::Bind {
            account,
            service_account,
            group,
            preset,
            level,
            role,
            workspace,
            on,
            condition,
            expires_at,
        } => {
            let subject = match (account, service_account, group) {
                (Some(id), None, None) => json!({ "account": id }),
                (None, Some(name), None) => json!({ "service_account": name }),
                (None, None, Some(id)) => json!({ "group": id }),
                _ => bail!("name one of --account, --service-account and --group"),
            };
            let grant = match (preset, level, role) {
                (Some(name), None, None) => json!({ "preset": name }),
                (None, Some(name), None) => json!({ "level": name }),
                (None, None, Some(name)) => json!({ "role": name }),
                _ => bail!("name one of --preset, --level and --role"),
            };
            let scope = match (workspace, on.scope()?) {
                (true, None) => json!({ "workspace": true }),
                (false, Some(scope)) => scope,
                _ => bail!(
                    "name one of --workspace, --project, --environment, --resource and --target"
                ),
            };
            let mut input = Map::new();
            input.insert("subject".into(), subject);
            input.insert("grant".into(), grant);
            input.insert("scope".into(), scope);
            if let Some(condition) = condition {
                let condition: Value =
                    serde_json::from_str(&condition).context("--condition is not JSON")?;
                input.insert("condition".into(), condition);
            }
            if let Some(at) = expires_at {
                input.insert("expires_at".into(), Value::String(at));
            }
            ("access.bindings.create", Value::Object(input), Shape::Json)
        }
        AccessAction::Unbind { id } => (
            "access.bindings.delete",
            json!({ "binding_id": id }),
            Shape::Json,
        ),
        AccessAction::Groups { action } => groups_call(action),
        AccessAction::ServiceAccounts { action } => match action {
            ServiceAccountsAction::List { json } => (
                "access.service_accounts.list",
                json!({}),
                json_or(json, Shape::Table(SERVICE_ACCOUNTS)),
            ),
            ServiceAccountsAction::Create { name } => (
                "access.service_accounts.create",
                json!({ "name": name }),
                Shape::Json,
            ),
            ServiceAccountsAction::Delete { name } => (
                "access.service_accounts.delete",
                json!({ "service_account": name }),
                Shape::Json,
            ),
        },
        AccessAction::Tokens { action } => tokens_call(action),
    })
}

fn groups_call(action: GroupsAction) -> (&'static str, Value, Shape) {
    match action {
        GroupsAction::List { json } => (
            "access.groups.list",
            json!({}),
            json_or(json, Shape::Table(GROUPS)),
        ),
        GroupsAction::Create {
            name,
            description,
            sso_group,
        } => {
            let mut input = Map::new();
            input.insert("name".into(), Value::String(name));
            if let Some(description) = description {
                input.insert("description".into(), Value::String(description));
            }
            if let Some(group) = sso_group {
                input.insert("sso_group".into(), Value::String(group));
            }
            ("access.groups.create", Value::Object(input), Shape::Json)
        }
        GroupsAction::Delete { group } => (
            "access.groups.delete",
            json!({ "group": group }),
            Shape::Json,
        ),
        GroupsAction::Add {
            group,
            account,
            service_account,
        } => {
            let mut input = Map::new();
            input.insert("group".into(), Value::String(group));
            if let Some(account) = account {
                input.insert("account".into(), Value::String(account));
            }
            if let Some(name) = service_account {
                input.insert("service_account".into(), Value::String(name));
            }
            (
                "access.groups.add_member",
                Value::Object(input),
                Shape::Json,
            )
        }
        GroupsAction::Remove { group, account } => (
            "access.groups.remove_member",
            json!({ "group": group, "account": account }),
            Shape::Json,
        ),
    }
}

fn tokens_call(action: TokensAction) -> (&'static str, Value, Shape) {
    let op = |name: &'static str, service_account: String, token: String| {
        (
            name,
            json!({ "service_account": service_account, "token_id": token }),
            Shape::Json,
        )
    };
    match action {
        TokensAction::List {
            service_account,
            json,
        } => (
            "access.tokens.list",
            json!({ "service_account": service_account }),
            json_or(json, Shape::Table(TOKENS)),
        ),
        TokensAction::Create {
            service_account,
            name,
            expires_in_days,
        } => {
            let mut input = Map::new();
            input.insert("service_account".into(), Value::String(service_account));
            input.insert("name".into(), Value::String(name));
            if let Some(days) = expires_in_days {
                input.insert("expires_in_days".into(), json!(days));
            }
            ("access.tokens.create", Value::Object(input), Shape::Json)
        }
        TokensAction::Pause {
            service_account,
            token,
        } => op("access.tokens.pause", service_account, token),
        TokensAction::Resume {
            service_account,
            token,
        } => op("access.tokens.resume", service_account, token),
        TokensAction::Roll {
            service_account,
            token,
            overlap_minutes,
        } => {
            let mut input = Map::new();
            input.insert("service_account".into(), Value::String(service_account));
            input.insert("token_id".into(), Value::String(token));
            if let Some(minutes) = overlap_minutes {
                input.insert("overlap_minutes".into(), json!(minutes));
            }
            ("access.tokens.roll", Value::Object(input), Shape::Json)
        }
        TokensAction::Revoke {
            service_account,
            token,
        } => op("access.tokens.revoke", service_account, token),
    }
}

/// The action an `audit` subcommand runs.
fn audit_call(action: AuditAction) -> (&'static str, Value, Shape) {
    match action {
        AuditAction::List {
            filter,
            before,
            limit,
            json,
        } => {
            let mut input = filter.input();
            if let Some(before) = before {
                input.insert("before".into(), Value::String(before));
            }
            if let Some(limit) = limit {
                input.insert("limit".into(), json!(limit));
            }
            (
                "audit.list",
                Value::Object(input),
                json_or(json, Shape::Entries),
            )
        }
        AuditAction::Export {
            filter,
            format,
            after,
            limit,
        } => {
            let mut input = filter.input();
            if let Some(format) = format {
                input.insert("format".into(), Value::String(format));
            }
            if let Some(after) = after {
                input.insert("after".into(), Value::String(after));
            }
            if let Some(limit) = limit {
                input.insert("limit".into(), json!(limit));
            }
            ("audit.export", Value::Object(input), Shape::Content)
        }
    }
}

/// A cell: a string as it is, an object as `key=value` pairs, nothing as `-`.
fn cell(value: &Value) -> String {
    match value {
        Value::Null => "-".to_owned(),
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| match value {
                Value::String(text) => format!("{key}={text}"),
                other => format!("{key}={other}"),
            })
            .collect::<Vec<_>>()
            .join(","),
        other => other.to_string(),
    }
}

fn table(columns: &[(&str, &str, usize)], rows: &Value) -> String {
    let line = |cells: Vec<String>| {
        cells
            .iter()
            .zip(columns)
            .map(|(text, (_, _, width))| format!("{text:<width$}"))
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end()
            .to_owned()
    };
    let mut lines = vec![line(
        columns.iter().map(|(h, _, _)| (*h).to_owned()).collect(),
    )];
    for row in rows.as_array().into_iter().flatten() {
        lines.push(line(
            columns.iter().map(|(_, k, _)| cell(&row[*k])).collect(),
        ));
    }
    lines.join("\n")
}

const ENTRIES: &[(&str, &str, usize)] = &[
    ("AT", "at", 30),
    ("ACTOR", "actor", 31),
    ("SOURCE", "source", 10),
    ("ACTION", "action", 32),
    ("TARGET", "target", 0),
];

/// What to print on standard output and standard error, and the exit code, for an answer.
fn printed(shape: Shape, body: &Value) -> (String, Option<String>, i32) {
    match shape {
        Shape::Json => (
            serde_json::to_string_pretty(body).unwrap_or_default(),
            None,
            EXIT_OK,
        ),
        Shape::Check => (
            body["because"].as_str().unwrap_or_default().to_owned(),
            None,
            if body["allowed"] == true {
                EXIT_OK
            } else {
                EXIT_REFUSED
            },
        ),
        Shape::Table(columns) => (table(columns, body), None, EXIT_OK),
        Shape::Entries => {
            let next = body["next"]
                .as_str()
                .map(|id| format!("next: --before {id}"));
            (table(ENTRIES, &body["entries"]), next, EXIT_OK)
        }
        Shape::Content => {
            let content = body["content"].as_str().unwrap_or_default();
            let next = body["next"]
                .as_str()
                .map(|id| format!("next: --after {id}"));
            (content.trim_end().to_owned(), next, EXIT_OK)
        }
    }
}

async fn run(call: anyhow::Result<(&'static str, Value, Shape)>) -> i32 {
    let outcome = async {
        let (name, input, shape) = call?;
        let (ok, body) = invoke(name, &input).await?;
        anyhow::Ok((ok, body, shape))
    }
    .await;
    match outcome {
        Ok((true, body, shape)) => {
            let (out, err, code) = printed(shape, &body);
            if !out.is_empty() {
                let _ = writeln!(std::io::stdout(), "{out}");
            }
            if let Some(err) = err {
                let _ = writeln!(std::io::stderr(), "{err}");
            }
            code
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

/// `ever-one access …`; the exit code.
pub(crate) async fn access(action: AccessAction) -> i32 {
    run(access_call(action)).await
}

/// `ever-one audit …`; the exit code.
pub(crate) async fn audit(action: AuditAction) -> i32 {
    run(Ok(audit_call(action))).await
}

/// `ever-one approvals`.
#[derive(Debug, Subcommand)]
pub(crate) enum ApprovalsAction {
    /// List approval requests on environments you can read, newest first.
    List {
        /// Only those in this state: `pending`, `approved`, `rejected`, `expired`, `void`,
        /// `used` or `canceled`.
        #[arg(long)]
        state: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one request with its decisions.
    Get {
        /// The request's id.
        request: String,
    },
    /// Approve a request you may decide (not your own). A rule that asks for a recent sign-in
    /// refuses an API key: approve in the console then.
    Approve {
        /// The request's id.
        request: String,
        /// A comment kept with the decision.
        #[arg(long)]
        comment: Option<String>,
    },
    /// Reject a request you may decide.
    Reject {
        /// The request's id.
        request: String,
        /// A comment kept with the decision.
        #[arg(long)]
        comment: Option<String>,
    },
    /// Cancel a pending request: your own, or any on an environment you manage.
    Cancel {
        /// The request's id.
        request: String,
    },
    /// Override the approvals a request waits for (`approvals:manage`, a person).
    Override {
        /// The request's id.
        request: String,
        /// Why, in 20 characters or more (kept in the audit log).
        #[arg(long)]
        reason: String,
    },
    /// An environment's approval rule.
    Rules {
        #[command(subcommand)]
        action: RulesAction,
    },
}

/// `ever-one approvals rules`.
#[derive(Debug, Subcommand)]
pub(crate) enum RulesAction {
    /// Show an environment's rule.
    Get {
        /// The environment's id.
        environment: String,
    },
    /// Set an environment's rule from JSON (`required_approvals`, `approvers`, `deployers`,
    /// `allowed_refs`, `require_checks`, `wait_minutes`, `recent_auth_minutes`, `freeze`).
    Set {
        /// The environment's id.
        environment: String,
        /// The rule, as JSON.
        #[arg(long)]
        rule: String,
    },
    /// Remove an environment's rule.
    Delete {
        /// The environment's id.
        environment: String,
    },
    /// Lift an environment's freezes for a while; its approvals are still asked for.
    Override {
        /// The environment's id.
        environment: String,
        /// Why, in 20 characters or more (kept in the audit log).
        #[arg(long)]
        reason: String,
        /// For how many minutes (60 by default, 1,440 at most).
        #[arg(long)]
        minutes: Option<u32>,
    },
}

const REQUESTS: &[(&str, &str, usize)] = &[
    ("ID", "id", 31),
    ("STATE", "state", 10),
    ("ACTION", "action", 12),
    ("ENVIRONMENT", "environment_id", 31),
    ("SUBJECT", "subject", 0),
];

/// The action an `approvals` subcommand runs.
fn approvals_call(action: ApprovalsAction) -> anyhow::Result<(&'static str, Value, Shape)> {
    let with_comment = |request: String, comment: Option<String>| {
        let mut input = Map::new();
        input.insert("request".into(), Value::String(request));
        if let Some(comment) = comment {
            input.insert("comment".into(), Value::String(comment));
        }
        Value::Object(input)
    };
    Ok(match action {
        ApprovalsAction::List { state, json } => (
            "approvals.requests.list",
            state.map_or_else(|| json!({}), |s| json!({ "state": s })),
            json_or(json, Shape::Table(REQUESTS)),
        ),
        ApprovalsAction::Get { request } => (
            "approvals.requests.get",
            json!({ "request": request }),
            Shape::Json,
        ),
        ApprovalsAction::Approve { request, comment } => (
            "approvals.requests.approve",
            with_comment(request, comment),
            Shape::Json,
        ),
        ApprovalsAction::Reject { request, comment } => (
            "approvals.requests.reject",
            with_comment(request, comment),
            Shape::Json,
        ),
        ApprovalsAction::Cancel { request } => (
            "approvals.requests.cancel",
            json!({ "request": request }),
            Shape::Json,
        ),
        ApprovalsAction::Override { request, reason } => (
            "approvals.requests.override",
            json!({ "request": request, "reason": reason }),
            Shape::Json,
        ),
        ApprovalsAction::Rules { action } => match action {
            RulesAction::Get { environment } => (
                "approvals.rules.get",
                json!({ "environment": environment }),
                Shape::Json,
            ),
            RulesAction::Set { environment, rule } => {
                let rule: Value = serde_json::from_str(&rule).context("--rule is not JSON")?;
                (
                    "approvals.rules.put",
                    json!({ "environment": environment, "rule": rule }),
                    Shape::Json,
                )
            }
            RulesAction::Delete { environment } => (
                "approvals.rules.delete",
                json!({ "environment": environment }),
                Shape::Json,
            ),
            RulesAction::Override {
                environment,
                reason,
                minutes,
            } => {
                let mut input = Map::new();
                input.insert("environment".into(), Value::String(environment));
                input.insert("reason".into(), Value::String(reason));
                if let Some(minutes) = minutes {
                    input.insert("minutes".into(), json!(minutes));
                }
                (
                    "approvals.rules.override",
                    Value::Object(input),
                    Shape::Json,
                )
            }
        },
    })
}

/// `ever-one approvals …`; the exit code.
pub(crate) async fn approvals(action: ApprovalsAction) -> i32 {
    run(approvals_call(action)).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        AccessAction, ApprovalsAction, AuditAction, AuditFilter, GroupsAction, Object, RulesAction,
        Shape, TokensAction, access_call, approvals_call, audit_call, printed,
    };
    use crate::resources_cli::{EXIT_OK, EXIT_REFUSED};

    /// The two command groups as clap builds them.
    #[derive(Debug, clap::Parser)]
    struct Probe {
        #[command(subcommand)]
        access: AccessAction,
    }

    #[derive(Debug, clap::Parser)]
    struct AuditProbe {
        #[command(subcommand)]
        audit: AuditAction,
    }

    #[derive(Debug, clap::Parser)]
    struct ApprovalsProbe {
        #[command(subcommand)]
        approvals: ApprovalsAction,
    }

    #[test]
    fn the_words_parse() {
        use clap::{CommandFactory as _, Parser as _};
        Probe::command().debug_assert();
        AuditProbe::command().debug_assert();
        ApprovalsProbe::command().debug_assert();
        let parsed = Probe::try_parse_from([
            "access",
            "check",
            "deployments:deploy",
            "--service-account",
            "ci",
            "--environment",
            "env_1",
        ])
        .unwrap();
        let (_, input, _) = access_call(parsed.access).unwrap();
        assert_eq!(
            input,
            json!({ "permission": "deployments:deploy", "subject": { "service_account": "ci" },
                    "scope": { "environment": "env_1" } })
        );
        assert!(
            Probe::try_parse_from([
                "access",
                "check",
                "x",
                "--account",
                "a",
                "--service-account",
                "b"
            ])
            .is_err(),
            "one subject at most"
        );
        let parsed =
            AuditProbe::try_parse_from(["audit", "list", "--action", "access.", "--limit", "20"])
                .unwrap();
        let (name, input, _) = audit_call(parsed.audit);
        assert_eq!(
            (name, input),
            ("audit.list", json!({ "action": "access.", "limit": 20 }))
        );
    }

    fn on_environment(id: &str) -> Object {
        Object {
            environment: Some(id.into()),
            ..Object::default()
        }
    }

    #[test]
    fn access_words_map_to_actions() {
        let (name, input, shape) = access_call(AccessAction::Check {
            permission: "deployments:deploy".into(),
            account: None,
            service_account: Some("ci".into()),
            on: on_environment("env_1"),
            json: false,
        })
        .unwrap();
        assert_eq!(name, "access.check");
        assert_eq!(
            input,
            json!({ "permission": "deployments:deploy", "subject": { "service_account": "ci" },
                    "scope": { "environment": "env_1" } })
        );
        assert_eq!(shape, Shape::Check);

        let (name, input, _) = access_call(AccessAction::Bind {
            account: None,
            service_account: None,
            group: Some("grp_1".into()),
            preset: Some("deployer".into()),
            level: None,
            role: None,
            workspace: false,
            on: on_environment("env_1"),
            condition: Some(r#"{"all":[]}"#.into()),
            expires_at: None,
        })
        .unwrap();
        assert_eq!(name, "access.bindings.create");
        assert_eq!(
            input,
            json!({ "subject": { "group": "grp_1" }, "grant": { "preset": "deployer" },
                    "scope": { "environment": "env_1" }, "condition": { "all": [] } })
        );

        // A binding names exactly one place: the workspace or one object.
        let both = access_call(AccessAction::Bind {
            account: Some("acc_1".into()),
            service_account: None,
            group: None,
            preset: None,
            level: Some("view".into()),
            role: None,
            workspace: true,
            on: on_environment("env_1"),
            condition: None,
            expires_at: None,
        });
        assert!(both.is_err());
        let two = Object {
            project: Some("prj_1".into()),
            ..on_environment("env_1")
        };
        assert!(two.scope().is_err());

        let (name, input, _) = access_call(AccessAction::Groups {
            action: GroupsAction::Add {
                group: "release".into(),
                account: Some("acc_1".into()),
                service_account: None,
            },
        })
        .unwrap();
        assert_eq!(
            (name, input),
            (
                "access.groups.add_member",
                json!({ "group": "release", "account": "acc_1" })
            )
        );
        let (name, input, _) = access_call(AccessAction::Tokens {
            action: TokensAction::Roll {
                service_account: "ci".into(),
                token: "key_1".into(),
                overlap_minutes: Some(30),
            },
        })
        .unwrap();
        assert_eq!(
            (name, input),
            (
                "access.tokens.roll",
                json!({ "service_account": "ci", "token_id": "key_1", "overlap_minutes": 30 })
            )
        );
    }

    #[test]
    fn approvals_words_map_to_actions() {
        let (name, input, shape) = approvals_call(ApprovalsAction::List {
            state: Some("pending".into()),
            json: false,
        })
        .unwrap();
        assert_eq!(
            (name, input),
            ("approvals.requests.list", json!({ "state": "pending" }))
        );
        assert_eq!(shape, Shape::Table(super::REQUESTS));
        let (name, input, _) = approvals_call(ApprovalsAction::Approve {
            request: "apr_1".into(),
            comment: Some("looks right".into()),
        })
        .unwrap();
        assert_eq!(
            (name, input),
            (
                "approvals.requests.approve",
                json!({ "request": "apr_1", "comment": "looks right" })
            )
        );
        let (name, input, _) = approvals_call(ApprovalsAction::Rules {
            action: RulesAction::Set {
                environment: "env_1".into(),
                rule: r#"{"required_approvals":1}"#.into(),
            },
        })
        .unwrap();
        assert_eq!(
            (name, input),
            (
                "approvals.rules.put",
                json!({ "environment": "env_1", "rule": { "required_approvals": 1 } })
            )
        );
        assert!(
            approvals_call(ApprovalsAction::Rules {
                action: RulesAction::Set {
                    environment: "env_1".into(),
                    rule: "{".into(),
                },
            })
            .is_err()
        );
    }

    #[test]
    fn audit_words_map_to_actions() {
        let (name, input, shape) = audit_call(AuditAction::List {
            filter: AuditFilter {
                action: Some("access.".into()),
                ..AuditFilter::default()
            },
            before: Some("aud_9".into()),
            limit: Some(50),
            json: false,
        });
        assert_eq!(name, "audit.list");
        assert_eq!(
            input,
            json!({ "action": "access.", "before": "aud_9", "limit": 50 })
        );
        assert_eq!(shape, Shape::Entries);
        let (name, input, _) = audit_call(AuditAction::Export {
            filter: AuditFilter::default(),
            format: Some("csv".into()),
            after: None,
            limit: None,
        });
        assert_eq!((name, input), ("audit.export", json!({ "format": "csv" })));
    }

    #[test]
    fn answers_print_as_their_shape() {
        let (out, _, code) = printed(
            Shape::Check,
            &json!({ "allowed": false, "because": "missing `deployments:deploy` on the workspace" }),
        );
        assert_eq!(out, "missing `deployments:deploy` on the workspace");
        assert_eq!(code, EXIT_REFUSED);
        let (_, _, code) = printed(Shape::Check, &json!({ "allowed": true, "because": "x" }));
        assert_eq!(code, EXIT_OK);
        let (out, _, _) = printed(
            Shape::Table(super::BINDINGS),
            &json!([{ "id": "rb_1", "subject": { "account": "acc_1" },
                      "grant": { "preset": "developer" }, "scope": { "project": "prj_1" },
                      "source": "manual" }]),
        );
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with("ID"), "{out}");
        assert!(
            lines[1].contains("account=acc_1") && lines[1].contains("preset=developer"),
            "{out}"
        );
        let (out, err, _) = printed(
            Shape::Content,
            &json!({ "content": "{\"id\":\"aud_1\"}\n", "next": "aud_1" }),
        );
        assert_eq!(out, "{\"id\":\"aud_1\"}");
        assert_eq!(err.as_deref(), Some("next: --after aud_1"));
    }
}
