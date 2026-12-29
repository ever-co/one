//! `ever-one accounts …` and `ever-one import project …` (spec 081 / H60 decision 10, plan §8):
//! connected accounts and imports on a running platform, through the routes under `/v1/accounts` as
//! the API key's account (`ONE_URL`, `ONE_API_KEY`). A one-time preview sends a piped token
//! directly over HTTPS. The other commands use the actions shared with the console and MCP.
//!
//! - `ever-one accounts providers|list|get|verify|scan|disconnect` read and manage the workspace's
//!   connections; `disconnect` asks first unless `--yes`.
//! - `ever-one accounts preview hetzner --token-stdin` reads inventory once without connecting
//!   an account or adopting a machine.
//! - `ever-one accounts connect <provider>` connects an account with the fields its method asks
//!   for: `--field NAME=VALUE`, or `--field NAME=-` (`--token-stdin` for `token`) to read the one
//!   value standard input holds.
//! - `ever-one accounts adopt <item>` adopts a found server, after a confirmation: the install
//!   command, shown once, or `--ssh USER@HOST[:PORT] --key FILE`; then it follows the adoption
//!   until it joins (`--no-wait` does not).
//! - `ever-one import project <item|FILE|aim_…>` plans an import (or reads one planned before),
//!   shows the plan, asks, applies it with an idempotency key and follows it until it is applied;
//!   `--plan` stops after the plan.
//!
//! **Secrets.** A field the provider marks secret, and a variable's value given as `NAME=-`, is
//! read from standard input, which must be piped (typed on a terminal it would show); a secret
//! field given as `NAME=VALUE`, which shows in the process list and the shell's history, is refused
//! before the connect is sent (only the providers' description is read first), without repeating
//! it. A private key is read from its file. None of them is printed, logged or put in an error,
//! and the arguments' `Debug` shows how many fields and variables were given, never their text.
//! The one value printed is what `adopt` answers to be shown once (the install command, else the
//! server's token), as the platform shows it.
//!
//! Exit codes: 0 done, 1 refused or not confirmed, 2 an error (the command line or the
//! environment refused among them). `adopt`: 2 also when the adoption ended without joining.
//! `import project`, as `ever-one deploy`: 0 applied, or applied before (with `--plan`: planned
//! with no blocker, or applying, which `--plan` does not follow); 1 nothing was applied by this
//! run, so it may run again (a blocker, a refusal, no confirmation, an error before the apply was
//! sent); 2 the command line or the environment was refused (nothing was sent), or the apply was
//! sent and did not end applied (the flow failed, the follow gave up, an error once it was sent:
//! how to finish it is printed).

use std::fmt;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use base64::Engine as _;
use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::deploy_flow_cli::{Io, Pace, Platform, Stdin, read_capped};
use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED};

/// The longest value read from standard input (a variable's limit; a field's is lower, and the
/// platform says so by name).
const VALUE_MAX: usize = 65_536;
/// The largest project file the platform reads (1 MiB).
const FILE_MAX: u64 = 1024 * 1024;
/// The largest private key `compute` takes (16 KiB).
const KEY_FILE_MAX: u64 = 16 * 1024;
/// The longest idempotency key.
const KEY_MAX: usize = 255;
/// Reads of a followed object that may fail in a row before the follow gives up.
const FOLLOW_FAILURES_MAX: u32 = 5;

/// A connection's state, as `accounts list --state` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ConnectionState {
    /// The credential reads what it read when connected.
    Ok,
    /// It reads less than before.
    Degraded,
    /// The provider refuses it.
    Revoked,
    /// Disconnected (listed with `--all` too).
    Disconnected,
}

impl ConnectionState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Degraded => "degraded",
            Self::Revoked => "revoked",
            Self::Disconnected => "disconnected",
        }
    }
}

/// `ever-one accounts`.
#[derive(Debug, Subcommand)]
pub(crate) enum AccountsAction {
    /// The account providers this installation has: how each connects (its methods and the
    /// fields each asks for, the secret ones marked) and what it lists.
    Providers {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// The workspace's connected accounts, newest first.
    List {
        /// One provider's (`fake`, `digitalocean`, …).
        #[arg(long)]
        provider: Option<String>,
        /// In this state.
        #[arg(long, value_enum)]
        state: Option<ConnectionState>,
        /// Disconnected ones too.
        #[arg(long)]
        all: bool,
        /// Page size (at most 200).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: Option<u32>,
        /// The `next` of the previous page.
        #[arg(long)]
        cursor: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// One connected account: what its credential reads and lacks, where it is kept (the field
    /// names, never a value) and the calls made this hour (JSON).
    Get {
        /// The connection (`acc_…`).
        connection: String,
    },
    /// Read server inventory once as JSON over HTTPS. No account or machine is added.
    Preview {
        /// Provider to query with a read-only token.
        #[arg(value_parser = ["hetzner"])]
        provider: String,
        /// Read the token from piped standard input. Never pass it as an argument.
        #[arg(long, required = true)]
        token_stdin: bool,
    },
    /// Connect an account you have at a provider: the credential is checked (read calls only)
    /// before anything is kept, then kept in the workspace's secrets backend; the first scan
    /// follows.
    Connect(ConnectArgs),
    /// Check a connection's credential again (read calls only): `ok`, `degraded` or `revoked`.
    Verify {
        /// The connection (`acc_…`).
        connection: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Scan a connected account now (read calls only).
    Scan {
        /// The connection (`acc_…`).
        connection: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Disconnect an account: its credential is erased and its scans stop. Nothing at the
    /// provider changes, and what was adopted or imported from it keeps working. Asks first
    /// unless `--yes`.
    Disconnect {
        /// The connection (`acc_…`).
        connection: String,
        /// Disconnect without asking.
        #[arg(long)]
        yes: bool,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Adopt a server found in a connected account as a server of the workspace, kept as your
    /// own: removing it from One later never deletes the machine. Asks first unless `--yes`.
    Adopt(AdoptArgs),
}

/// `ever-one accounts connect`.
#[derive(Args)]
pub(crate) struct ConnectArgs {
    /// The provider (`ever-one accounts providers`).
    provider: String,
    /// A name for the connection (default: the account's name at the provider).
    #[arg(long)]
    name: Option<String>,
    /// The connect method (`token`, `key_pair`, …; default: the provider's first).
    #[arg(long)]
    method: Option<String>,
    /// A field of the method: `NAME=VALUE`, or `NAME=-` to read its value from standard input
    /// (piped, its line end dropped; one field at most). A field the provider marks secret is
    /// taken from standard input only. Never printed.
    #[arg(long = "field", value_name = "NAME=VALUE")]
    fields: Vec<String>,
    /// Read the `token` field from standard input (`--field token=-`).
    #[arg(long)]
    token_stdin: bool,
    /// Print the JSON.
    #[arg(long)]
    json: bool,
}

impl fmt::Debug for ConnectArgs {
    /// How many fields were given, never their text: a value given by mistake as an argument,
    /// without its name, may itself read as `name=`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectArgs")
            .field("provider", &self.provider)
            .field("method", &self.method)
            .field("fields", &self.fields.len())
            .field("token_stdin", &self.token_stdin)
            .finish_non_exhaustive()
    }
}

/// `ever-one accounts adopt`.
#[derive(Debug, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one field per command-line switch"
)]
pub(crate) struct AdoptArgs {
    /// The found server (`dsi_…`, `ever-one discover items --source account.<provider>:acc_…`).
    item: String,
    /// The server's name in One (default: the provider and the machine's id there). Give the
    /// same on every try of one adoption.
    #[arg(long)]
    name: Option<String>,
    /// Have One install the agent over SSH: `USER@HOST[:PORT]`, or `USER@` for the server's
    /// public address at the provider. Without it, the answer shows the install command, once,
    /// to run on the machine.
    #[arg(long, value_name = "USER@HOST[:PORT]", requires = "key")]
    ssh: Option<String>,
    /// With `--ssh`: the private key's file. Sealed by `compute`, never printed, and forgotten once
    /// the adoption joins or expires unless `--keep-key`.
    #[arg(long, value_name = "FILE", requires = "ssh")]
    key: Option<PathBuf>,
    /// With `--ssh`: the host key the machine must present (`SHA256:…`, as `ssh-keygen -l`
    /// prints it). Without it the first one presented is trusted and pinned.
    #[arg(long, requires = "ssh")]
    host_key: Option<String>,
    /// With `--ssh`: keep the key in `compute` after the adoption ends (for SSH repair later).
    #[arg(long, requires = "ssh")]
    keep_key: bool,
    /// Do not follow the adoption until it joins.
    #[arg(long)]
    no_wait: bool,
    /// Adopt without asking.
    #[arg(long)]
    yes: bool,
    /// Print the adoption's answer as JSON.
    #[arg(long)]
    json: bool,
}

/// `ever-one import`.
#[derive(Debug, Subcommand)]
pub(crate) enum ImportAction {
    /// Import a project from a connected account or a platform's project file: planned, shown,
    /// confirmed, applied through the Git deploy flow and followed until it is applied. Nothing at
    /// the source changes.
    Project(ProjectArgs),
}

/// `ever-one import project`.
#[derive(Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one field per command-line switch"
)]
pub(crate) struct ProjectArgs {
    /// A project found in a connected account (`dsi_…`), a platform's project file (its path;
    /// `./dsi_…` for a file of such a name), or an import planned before (`aim_…`), applied as it
    /// was planned.
    #[arg(value_name = "ITEM|FILE|IMPORT")]
    source: String,
    /// The project in One: an existing project's slug, or a new one's name (default: the source
    /// project's name).
    #[arg(long)]
    project: Option<String>,
    /// The environment (default: production).
    #[arg(long = "env")]
    environment: Option<String>,
    /// The resource's name.
    #[arg(long)]
    resource: Option<String>,
    /// Where it runs (`tgt_…`).
    #[arg(long)]
    target: Option<String>,
    /// The branch, tag or commit to deploy (default: the source's branch).
    #[arg(long = "ref")]
    reference: Option<String>,
    /// A variable's value: `NAME=VALUE`, or `NAME=-` to read it from standard input (piped, its
    /// line end dropped; one at most; not read with `--plan`). Give a secret as `NAME=-`: an
    /// argument shows in the process list and the shell's history. Never printed.
    #[arg(long = "var", value_name = "NAME=VALUE")]
    vars: Vec<String>,
    /// Also copy the variables' values from the provider, when it gives them: they go to the deploy
    /// flow's sealed store and are never shown.
    #[arg(long)]
    copy_values: bool,
    /// Plan only: show the plan and apply nothing.
    #[arg(long)]
    plan: bool,
    /// Apply without asking (the plan is still shown).
    #[arg(long)]
    yes: bool,
    /// The apply's idempotency key (one is made and printed when none is given). Only a run on the
    /// import's `aim_…` with the same key and values answers the same import, or finishes one whose
    /// apply stopped: a `dsi_…` or a FILE plans a new import on every run.
    #[arg(long)]
    key: Option<String>,
    /// With an `aim_…` of a project file's import: the file again (it is never kept).
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Print JSON: the plan, then the import.
    #[arg(long)]
    json: bool,
}

impl fmt::Debug for ProjectArgs {
    /// How many variables were given, never their text (a value given without its name may read as
    /// `NAME=`); never the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectArgs")
            .field("source", &self.source)
            .field("project", &self.project)
            .field("vars", &self.vars.len())
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

/// The names of `NAME=VALUE` arguments, for `--token-stdin` to check the token is not named twice:
/// what is left of the first `=` when it passes `name_ok`, else a placeholder. Never printed.
fn names(args: &[String], name_ok: fn(&str) -> bool) -> Vec<&str> {
    args.iter()
        .map(|a| match a.split_once('=') {
            Some((n, _)) if name_ok(n) => n,
            Some(_) => "(not a name)",
            None => "(not NAME=VALUE)",
        })
        .collect()
}

// ── what is read before anything is sent ─────────────────────────────────────────────────────

/// One `NAME=VALUE` or `NAME=-` argument, read: the value, and whether it came from standard
/// input. No `Debug`: it holds a value.
struct Given {
    name: String,
    value: String,
    piped: bool,
}

/// Reads `NAME=VALUE` / `NAME=-` arguments (`flag` names them in an error), the one `-` from
/// standard input unless `skip_stdin`. An error names a valid name at most, never a value.
fn given(
    args: &[String],
    flag: &str,
    name_ok: fn(&str) -> bool,
    rule: &str,
    stdin: Stdin<'_>,
    skip_stdin: bool,
) -> Result<Vec<Given>, String> {
    let mut out: Vec<Given> = Vec::new();
    let mut piped: Option<usize> = None;
    for raw in args {
        let Some((name, value)) = raw.split_once('=') else {
            return Err(format!(
                "a `{flag}` is NAME=VALUE, or NAME=- to read the value from standard input"
            ));
        };
        if !name_ok(name) {
            return Err(format!("a `{flag}` name is {rule}"));
        }
        if out.iter().any(|g| g.name == name) {
            return Err(format!("`{name}` is named twice"));
        }
        if value == "-" {
            if let Some(first) = piped {
                return Err(format!(
                    "only one value is read from standard input, and `{}` is",
                    out[first].name
                ));
            }
            piped = Some(out.len());
        }
        out.push(Given {
            name: name.to_owned(),
            value: value.to_owned(),
            piped: value == "-",
        });
    }
    if let Some(at) = piped
        && !skip_stdin
    {
        out[at].value = from_stdin(&out[at].name, flag, stdin)?;
    }
    Ok(out)
}

/// The value standard input holds, its one line end dropped: never read from a terminal.
fn from_stdin(name: &str, flag: &str, stdin: Stdin<'_>) -> Result<String, String> {
    let Stdin { terminal, read } = stdin;
    if terminal {
        return Err(format!(
            "`{flag} {name}=-` reads the value from standard input: pipe it in (typed here, it would show)"
        ));
    }
    let text = read().map_err(|e| format!("standard input: {}", e.kind()))?;
    let value = text
        .strip_suffix('\n')
        .map_or(text.as_str(), |t| t.strip_suffix('\r').unwrap_or(t));
    if value.is_empty() {
        return Err(format!("standard input held no value for `{name}`"));
    }
    if value.len() > VALUE_MAX {
        return Err(format!(
            "the value of `{name}` read from standard input is longer than the platform takes ({VALUE_MAX} bytes)"
        ));
    }
    Ok(value.to_owned())
}

/// A credential field's name: lower-case letters, digits and `_`.
fn field_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A variable's name, as the platform takes it.
fn variable_name_ok(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// An id as it goes into a path: letters, digits and `_` only.
fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// At most `max` bytes of the file at `path` (`what` names it in an error).
fn read_file(path: &Path, max: u64, what: &str) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| {
        format!(
            "the {what} {} could not be read: {}",
            path.display(),
            e.kind()
        )
    })?;
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).map_err(|e| {
        format!(
            "the {what} {} could not be read: {}",
            path.display(),
            e.kind()
        )
    })?;
    if bytes.len() as u64 > max {
        return Err(format!(
            "the {what} {} is larger than {} KiB",
            path.display(),
            max / 1024
        ));
    }
    Ok(bytes)
}

/// A project file as `accounts.imports.plan` and `.apply` take it.
fn file_input(path: &Path) -> Result<Value, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} names no file", path.display()))?;
    let bytes = read_file(path, FILE_MAX, "project file")?;
    Ok(json!({ "name": name,
               "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes) }))
}

/// A query string of the pairs given (`?a=b&c=d`, each part percent-encoded), or nothing.
fn query(pairs: &[(&str, Option<String>)]) -> String {
    let encode = |text: &str| {
        text.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect::<String>()
    };
    let parts: Vec<String> = pairs
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={}", encode(v))))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

// ── talking to the platform ──────────────────────────────────────────────────────────────────

/// What a request came back with.
enum Got {
    /// A 2xx: its body.
    Done(Value),
    /// A 4xx: the problem the platform answered.
    Refused(Value),
    /// A 5xx, or the platform could not be reached.
    Failed(anyhow::Error),
}

async fn send(
    platform: &Platform,
    method: Method,
    path: &str,
    body: Option<&Value>,
    key: Option<&str>,
) -> Got {
    match platform.send(method, path, body, key).await {
        Ok(a) if (200..300).contains(&a.status) => Got::Done(a.body),
        Ok(a) if a.status >= 500 => Got::Failed(anyhow!(
            "the platform answered {}: {}",
            a.status,
            detail(&a.body)
        )),
        Ok(a) => Got::Refused(a.body),
        Err(e) => Got::Failed(e),
    }
}

/// A refusal the platform answered, as the person reads it.
fn detail(body: &Value) -> String {
    body["detail"]
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned)
}

fn say(io: &mut Io<'_>, text: &str) {
    let _ = writeln!(io.out, "{text}");
}

fn note(io: &mut Io<'_>, text: &str) {
    let _ = writeln!(io.err, "{text}");
}

fn refused(io: &mut Io<'_>, why: &str) -> i32 {
    note(io, &format!("refused: {why}"));
    EXIT_REFUSED
}

fn failed(io: &mut Io<'_>, why: &str) -> i32 {
    note(io, &format!("error: {why}"));
    EXIT_ERROR
}

fn pretty(body: &Value) -> String {
    serde_json::to_string_pretty(body).unwrap_or_default()
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        Value::Array(list) if list.is_empty() => "-".to_owned(),
        Value::Array(list) => list.iter().map(text).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// Whether to go on: `--yes`, or a person answered yes on the terminal, as `ever-one adopt` asks
/// (without a terminal, `--yes` is needed).
fn confirmed(io: &mut Io<'_>, yes: bool, question: &str) -> Result<bool, &'static str> {
    crate::discovery_cli::confirmed(yes, io.terminal, question, &mut io.answer, &mut io.err)
}

/// Reads `path` every `pace.every` until its `state` is one `ended` takes, or `pace.max` passed;
/// each new state is said on standard error. The last view, and whether it ended. A `429` (the
/// platform's or a gateway's limit), a `5xx` or no answer is tried again, up to
/// [`FOLLOW_FAILURES_MAX`] in a row; any other refusal ends the follow.
async fn follow(
    platform: &Platform,
    io: &mut Io<'_>,
    path: &str,
    pace: Pace,
    ended: fn(&str) -> bool,
) -> anyhow::Result<(Value, bool)> {
    let started = tokio::time::Instant::now();
    let mut last = String::new();
    let mut failures = 0;
    loop {
        let got = match platform.send(Method::GET, path, None, None).await {
            Ok(a) if a.status == 429 => {
                Got::Failed(anyhow!("the platform answered 429: {}", detail(&a.body)))
            }
            Ok(a) if (200..300).contains(&a.status) => Got::Done(a.body),
            Ok(a) if a.status >= 500 => Got::Failed(anyhow!(
                "the platform answered {}: {}",
                a.status,
                detail(&a.body)
            )),
            Ok(a) => Got::Refused(a.body),
            Err(e) => Got::Failed(e),
        };
        match got {
            Got::Done(view) => {
                failures = 0;
                let state = view["state"].as_str().unwrap_or_default().to_owned();
                if state != last {
                    note(io, &format!("state      {state}"));
                    last.clone_from(&state);
                }
                if ended(&state) {
                    return Ok((view, true));
                }
                if started.elapsed() >= pace.max {
                    return Ok((view, false));
                }
            }
            Got::Refused(body) => return Err(anyhow!("{}", detail(&body))),
            Got::Failed(e) => {
                failures += 1;
                if failures >= FOLLOW_FAILURES_MAX {
                    return Err(e);
                }
            }
        }
        tokio::time::sleep(pace.every).await;
    }
}

// ── ever-one accounts ────────────────────────────────────────────────────────────────────────

/// What `accounts` reads before it sends anything: the fields of a `connect`, a key file.
enum Prepared {
    Nothing,
    PreviewToken(String),
    Fields(Vec<Given>),
    Key(Option<String>),
}

fn prepare(action: &AccountsAction, stdin: Stdin<'_>) -> Result<Prepared, String> {
    match action {
        AccountsAction::Preview { token_stdin, .. } => {
            if !token_stdin || stdin.terminal {
                return Err("pipe a read-only token to `--token-stdin`".into());
            }
            let token = from_stdin("token", "--token-stdin", stdin)?;
            if token.len() > 256 || !token.bytes().all(|b| b.is_ascii_graphic()) {
                return Err("expected a single token of at most 256 printable ASCII bytes without whitespace".into());
            }
            Ok(Prepared::PreviewToken(token))
        }
        AccountsAction::Connect(args) => {
            let mut fields = args.fields.clone();
            if args.token_stdin {
                if names(&fields, field_name_ok).contains(&"token") {
                    return Err("`--token-stdin` and `--field token=…` name the token twice".into());
                }
                fields.push("token=-".into());
            }
            given(
                &fields,
                "--field",
                field_name_ok,
                "lower-case letters, digits and `_`",
                stdin,
                false,
            )
            .map(Prepared::Fields)
        }
        AccountsAction::Adopt(args) => match &args.key {
            Some(path) => {
                let bytes = read_file(path, KEY_FILE_MAX, "key file")?;
                String::from_utf8(bytes)
                    .map(|k| Prepared::Key(Some(k)))
                    .map_err(|_| format!("the key file {} is not text", path.display()))
            }
            None => Ok(Prepared::Key(None)),
        },
        _ => Ok(Prepared::Nothing),
    }
}

/// The connect request for `args` and its fields, against the provider's description
/// (`accounts.providers`): every field of the method, none other, a secret one only from standard
/// input. An error names fields, never a value.
fn connect_body(
    args: &ConnectArgs,
    fields: Vec<Given>,
    providers: &Value,
) -> Result<Value, String> {
    let all = providers["providers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let provider = all
        .iter()
        .find(|p| p["id"] == args.provider.as_str())
        .ok_or_else(|| {
            let ids: Vec<String> = all.iter().map(|p| text(&p["id"])).collect();
            format!(
                "no provider `{}` here (this installation has: {})",
                args.provider,
                if ids.is_empty() {
                    "none".to_owned()
                } else {
                    ids.join(", ")
                }
            )
        })?;
    let methods = provider["methods"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let method = match &args.method {
        Some(name) => methods.iter().find(|m| m["method"] == name.as_str()),
        None => methods.first(),
    }
    .ok_or_else(|| {
        let names: Vec<String> = methods.iter().map(|m| text(&m["method"])).collect();
        format!("`{}` connects with {}", args.provider, names.join(", "))
    })?;
    let method_name = text(&method["method"]);
    let declared = method["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for g in &fields {
        let field = declared
            .iter()
            .find(|f| f["name"] == g.name.as_str())
            .ok_or_else(|| {
                let names: Vec<String> = declared.iter().map(|f| text(&f["name"])).collect();
                format!(
                    "`{}` is not a field of the {method_name} method (its fields: {})",
                    g.name,
                    names.join(", ")
                )
            })?;
        if field["secret"] == true && !g.piped {
            return Err(format!(
                "`{0}` is a secret: give it on standard input (`--field {0}=-`), never as an argument, which shows in the process list and the shell's history",
                g.name
            ));
        }
    }
    let missing: Vec<String> = declared
        .iter()
        .filter(|f| !fields.iter().any(|g| f["name"] == g.name.as_str()))
        .map(|f| {
            let name = text(&f["name"]);
            if f["secret"] == true {
                format!("`{name}` (a secret: `--field {name}=-`)")
            } else {
                format!("`{name}`")
            }
        })
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "the {method_name} method also needs {}",
            missing.join(", ")
        ));
    }
    let values: Map<String, Value> = fields
        .into_iter()
        .map(|g| (g.name, Value::String(g.value)))
        .collect();
    let mut body = json!({ "provider": args.provider, "fields": values });
    if let Some(name) = &args.name {
        body["name"] = json!(name);
    }
    if let Some(method) = &args.method {
        body["method"] = json!(method);
    }
    Ok(body)
}

/// The providers, one per line.
fn providers_table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<16} {:<9} {:<28} TITLE",
        "ID", "FAMILY", "METHODS"
    )];
    for p in body["providers"].as_array().into_iter().flatten() {
        let methods: Vec<String> = p["methods"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| text(&m["method"]))
            .collect();
        lines.push(format!(
            "{:<16} {:<9} {:<28} {}",
            text(&p["id"]),
            text(&p["family"]),
            methods.join(","),
            text(&p["title"])
        ));
    }
    lines.join("\n")
}

/// The connections, one per line, and the next page's cursor.
fn accounts_table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<14} {:<13} NAME",
        "ID", "PROVIDER", "STATE"
    )];
    for c in body["accounts"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{:<31} {:<14} {:<13} {}",
            text(&c["id"]),
            text(&c["provider"]),
            text(&c["state"]),
            text(&c["name"])
        ));
    }
    if let Some(next) = body["next"].as_str() {
        lines.push(format!("next page: --cursor {next}"));
    }
    lines.join("\n")
}

/// A scan's answer in one line.
fn scan_text(scan: &Value) -> String {
    match scan["id"].as_str() {
        Some(id) => format!("{id} {}", text(&scan["status"])),
        None => scan.to_string(),
    }
}

/// A connection: what its credential reads and lacks, where it is kept (field names only).
fn connection_text(c: &Value) -> String {
    let mut lines = vec![format!(
        "{} {} {}: {}",
        text(&c["id"]),
        text(&c["provider"]),
        text(&c["name"]),
        text(&c["state"])
    )];
    lines.push(format!("reads      {}", text(&c["kinds_readable"])));
    if c["kinds_missing"].as_array().is_some_and(|m| !m.is_empty()) {
        lines.push(format!("lacks      {}", text(&c["kinds_missing"])));
    }
    lines.push(format!(
        "kept in    {} (fields {})",
        text(&c["credential"]["backend"]),
        text(&c["credential"]["fields"])
    ));
    if let Some(error) = c["last_error"].as_str() {
        lines.push(format!("last error {error}"));
    }
    if let Some(scan) = c.get("first_scan").filter(|s| !s.is_null()) {
        lines.push(format!("first scan {}", scan_text(scan)));
    }
    lines.join("\n")
}

/// `ever-one accounts …` on the process's streams; the exit code.
pub(crate) async fn accounts(action: AccountsAction) -> i32 {
    let (mut stdout, mut stderr) = (std::io::stdout(), std::io::stderr());
    let terminal = std::io::stdin().is_terminal();
    let mut read = || read_capped(std::io::stdin().lock());
    let prepared = match prepare(
        &action,
        Stdin {
            terminal,
            read: &mut read,
        },
    ) {
        Ok(p) => p,
        Err(why) => {
            let _ = writeln!(stderr, "error: {why}");
            return EXIT_ERROR;
        }
    };
    let platform = if matches!(action, AccountsAction::Preview { .. }) {
        Platform::for_preview(
            &std::env::var("ONE_URL").unwrap_or_default(),
            std::env::var("ONE_API_KEY").unwrap_or_default(),
        )
        .map_err(|_| anyhow!("preview requires an HTTPS ONE_URL and ONE_API_KEY"))
    } else {
        Platform::from_env()
    };
    let platform = match platform {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e:#}");
            return EXIT_ERROR;
        }
    };
    let mut answer = std::io::stdin().lock();
    let mut io = Io {
        out: &mut stdout,
        err: &mut stderr,
        terminal,
        answer: &mut answer,
    };
    run_accounts(&platform, action, prepared, &mut io, Pace::default()).await
}

/// One request whose answer is printed as JSON or by `shape`.
async fn shown(
    platform: &Platform,
    io: &mut Io<'_>,
    method: Method,
    path: &str,
    json: bool,
    shape: fn(&Value) -> String,
) -> i32 {
    match send(platform, method, path, None, None).await {
        Got::Done(body) => {
            say(io, &if json { pretty(&body) } else { shape(&body) });
            EXIT_OK
        }
        Got::Refused(body) => refused(io, &detail(&body)),
        Got::Failed(e) => failed(io, &format!("{e:#}")),
    }
}

/// A connection argument that is not a connection's id: refused before anything is sent.
fn not_a_connection(io: &mut Io<'_>, id: &str) -> i32 {
    failed(io, &format!("`{id}` is not a connection id (acc_…)"))
}

async fn run_accounts(
    platform: &Platform,
    action: AccountsAction,
    prepared: Prepared,
    io: &mut Io<'_>,
    pace: Pace,
) -> i32 {
    let connection_of = |id: &str| id_ok(id).then(|| format!("/v1/accounts/{id}"));
    match action {
        AccountsAction::Providers { json } => {
            shown(
                platform,
                io,
                Method::GET,
                "/v1/accounts/providers",
                json,
                providers_table,
            )
            .await
        }
        AccountsAction::List {
            provider,
            state,
            all,
            limit,
            cursor,
            json,
        } => {
            let path = format!(
                "/v1/accounts{}",
                query(&[
                    ("provider", provider),
                    ("state", state.map(|s| s.as_str().to_owned())),
                    ("all", all.then(|| "true".to_owned())),
                    ("limit", limit.map(|l| l.to_string())),
                    ("cursor", cursor),
                ])
            );
            shown(platform, io, Method::GET, &path, json, accounts_table).await
        }
        AccountsAction::Get { connection } => match connection_of(&connection) {
            Some(path) => shown(platform, io, Method::GET, &path, true, pretty).await,
            None => not_a_connection(io, &connection),
        },
        AccountsAction::Preview { provider, .. } => match prepared {
            Prepared::PreviewToken(token) => preview(platform, io, &provider, &token).await,
            _ => failed(io, "the preview token was not read"),
        },
        AccountsAction::Verify { connection, json } => match connection_of(&connection) {
            Some(path) => {
                let path = format!("{path}/verify");
                shown(platform, io, Method::POST, &path, json, connection_text).await
            }
            None => not_a_connection(io, &connection),
        },
        AccountsAction::Scan { connection, json } => match connection_of(&connection) {
            Some(path) => {
                let path = format!("{path}/scan");
                shown(platform, io, Method::POST, &path, json, scan_text).await
            }
            None => not_a_connection(io, &connection),
        },
        AccountsAction::Disconnect {
            connection,
            yes,
            json,
        } => {
            let Some(path) = connection_of(&connection) else {
                return not_a_connection(io, &connection);
            };
            let question = format!(
                "Disconnect {connection}? Its credential is erased; nothing at the provider changes."
            );
            match confirmed(io, yes, &question) {
                Ok(true) => {}
                Ok(false) => return refused(io, "not confirmed: nothing was disconnected"),
                Err(why) => return refused(io, why),
            }
            shown(platform, io, Method::DELETE, &path, json, |c| {
                format!(
                    "disconnected {} ({} {}): its credential was erased; nothing at the provider changed",
                    text(&c["id"]),
                    text(&c["provider"]),
                    text(&c["name"])
                )
            })
            .await
        }
        AccountsAction::Connect(args) => {
            let Prepared::Fields(fields) = prepared else {
                return failed(io, "the fields were not read");
            };
            connect(platform, io, &args, fields).await
        }
        AccountsAction::Adopt(args) => {
            let Prepared::Key(key) = prepared else {
                return failed(io, "the key file was not read");
            };
            adopt(platform, io, &args, key, pace).await
        }
    }
}

/// Only show server metadata. A malformed response, a nested field or a reflected credential
/// invalidates the entire report before any of it reaches the terminal.
fn preview_report(platform: &Platform, body: &Value, provider: &str, token: &str) -> Option<Value> {
    if body["mode"] != "preview" || body["provider"] != provider {
        return None;
    }
    let safe = |text: &str| !text.contains(token) && !platform.echoes_key(text);
    let mut items = Vec::new();
    for server in body["items"].as_array()? {
        let id = server["id"].as_str()?;
        let name = server["name"].as_str()?;
        if server["kind"] != "cloud.server" || !safe(id) || !safe(name) {
            return None;
        }
        let mut facts = Map::new();
        for (field, value) in server["facts"].as_object()? {
            if !matches!(
                field.as_str(),
                "region"
                    | "zone"
                    | "size"
                    | "vcpus"
                    | "memory_mb"
                    | "memory_gb"
                    | "disk_gb"
                    | "architecture"
                    | "status"
                    | "ipv4"
            ) {
                continue;
            }
            match value {
                Value::String(s) if safe(s) => {}
                Value::Number(n) if safe(&n.to_string()) => {}
                Value::Null => {}
                _ => return None,
            }
            facts.insert(field.clone(), value.clone());
        }
        items.push(json!({"kind":"cloud.server","id":id,"name":name,"facts":facts}));
    }
    Some(json!({"mode":"preview","provider":provider,"items":items}))
}

/// One direct request. Neither a transport error nor the platform's problem body is printable
/// here because either could include the submitted credential.
async fn preview(platform: &Platform, io: &mut Io<'_>, provider: &str, token: &str) -> i32 {
    let body = json!({"provider":provider,"fields":{"token":token}});
    let Ok(reply) = platform
        .send(Method::POST, "/v1/accounts/preview", Some(&body), None)
        .await
    else {
        return failed(io, "could not reach the platform for an inventory preview");
    };
    match reply.status {
        200 => {
            let Some(report) = preview_report(platform, &reply.body, provider, token) else {
                return failed(io, "invalid inventory preview response");
            };
            say(io, &pretty(&report));
            EXIT_OK
        }
        400..=499 => refused(io, "the platform refused the inventory preview"),
        _ => failed(io, "the inventory preview failed"),
    }
}

/// `ever-one accounts connect`: the provider's description, the request checked against it, the
/// connect.
async fn connect(
    platform: &Platform,
    io: &mut Io<'_>,
    args: &ConnectArgs,
    fields: Vec<Given>,
) -> i32 {
    let providers = match send(platform, Method::GET, "/v1/accounts/providers", None, None).await {
        Got::Done(body) => body,
        Got::Refused(body) => return refused(io, &detail(&body)),
        Got::Failed(e) => return failed(io, &format!("{e:#}")),
    };
    let body = match connect_body(args, fields, &providers) {
        Ok(body) => body,
        Err(why) => return failed(io, &why),
    };
    match send(platform, Method::POST, "/v1/accounts", Some(&body), None).await {
        Got::Done(c) => {
            say(
                io,
                &if args.json {
                    pretty(&c)
                } else {
                    connection_text(&c)
                },
            );
            EXIT_OK
        }
        Got::Refused(body) => refused(io, &detail(&body)),
        Got::Failed(e) => failed(io, &format!("{e:#}")),
    }
}

/// `--ssh USER@HOST[:PORT]`: the user, the host (`None`: the server's public address) and the
/// port. An error never repeats the text.
fn ssh_target(text: &str) -> Result<(String, Option<String>, Option<u16>), &'static str> {
    let (user, rest) = text
        .split_once('@')
        .ok_or("`--ssh` is USER@HOST[:PORT], or USER@ for the server's public address")?;
    if user.is_empty() || user.len() > 64 {
        return Err("`--ssh` names a user of 1 to 64 characters");
    }
    let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
        let (host, after) = inner
            .split_once(']')
            .ok_or("an IPv6 address in `--ssh` is in brackets: USER@[ADDRESS]:PORT")?;
        match after {
            "" => (host, None),
            _ => (
                host,
                Some(
                    after
                        .strip_prefix(':')
                        .ok_or("`--ssh` is USER@[ADDRESS]:PORT")?,
                ),
            ),
        }
    } else {
        match rest.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        }
    };
    let port = port
        .map(|p| {
            p.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or("the port in `--ssh` is 1 to 65535")
        })
        .transpose()?;
    if host.len() > 253 {
        return Err("the host in `--ssh` is at most 253 characters");
    }
    Ok((
        user.to_owned(),
        (!host.is_empty()).then(|| host.to_owned()),
        port,
    ))
}

/// The adoption request for `args`, with the private key read from its file.
fn adopt_body(args: &AdoptArgs, key: Option<String>) -> Result<Value, String> {
    let method = if args.ssh.is_some() { "ssh" } else { "connect" };
    let mut body = json!({ "item": args.item, "method": method });
    if let Some(name) = &args.name {
        body["name"] = json!(name);
    }
    if let Some(ssh) = &args.ssh {
        let (user, host, port) = ssh_target(ssh)?;
        let private_key =
            key.ok_or("`--ssh` needs `--key FILE`, the private key One connects with")?;
        let mut target = json!({ "user": user, "private_key": private_key });
        if let Some(host) = host {
            target["host"] = json!(host);
        }
        if let Some(port) = port {
            target["port"] = json!(port);
        }
        if let Some(host_key) = &args.host_key {
            target["host_key"] = json!(host_key);
        }
        if args.keep_key {
            target["keep_key"] = json!(true);
        }
        body["ssh"] = target;
    }
    Ok(body)
}

/// `ever-one accounts adopt`: a confirmation, the adoption (the install command shown once), then
/// the follow until it joins.
async fn adopt(
    platform: &Platform,
    io: &mut Io<'_>,
    args: &AdoptArgs,
    key: Option<String>,
    pace: Pace,
) -> i32 {
    let body = match adopt_body(args, key) {
        Ok(body) => body,
        Err(why) => return failed(io, &why),
    };
    let question = format!(
        "Adopt {} as a server of the workspace? Nothing changes at its provider, and removing it from One later never deletes the machine.",
        args.item
    );
    match confirmed(io, args.yes, &question) {
        Ok(true) => {}
        Ok(false) => return refused(io, "not confirmed: nothing was adopted"),
        Err(why) => return refused(io, why),
    }
    let answer = match send(
        platform,
        Method::POST,
        "/v1/accounts/adoptions",
        Some(&body),
        None,
    )
    .await
    {
        Got::Done(answer) => answer,
        Got::Refused(body) => return refused(io, &detail(&body)),
        Got::Failed(e) => return failed(io, &format!("{e:#}")),
    };
    let adoption = &answer["adoption"];
    if args.json {
        say(io, &pretty(&answer));
    } else {
        say(
            io,
            &format!(
                "adoption   {} of {} as server {} ({})",
                text(&adoption["id"]),
                text(&adoption["native_id"]),
                text(&answer["server"]),
                text(&adoption["method"])
            ),
        );
        // The values shown once: the platform keeps a hash only.
        if let Some(install) = answer["install"].as_str() {
            say(io, "Run this on the machine, once; it is shown only now:");
            say(io, &format!("  {install}"));
        } else if let Some(token) = answer["token"].as_str() {
            say(io, &format!("The server's token, shown only now: {token}"));
        }
    }
    for said in ["warning", "next"] {
        if let Some(line) = answer[said].as_str() {
            note(io, &format!("{said}: {line}"));
        }
    }
    let Some(id) = adoption["id"].as_str().filter(|id| id_ok(id)) else {
        return failed(io, "the adoption's answer named no adoption");
    };
    if args.no_wait {
        return EXIT_OK;
    }
    let path = format!("/v1/accounts/adoptions/{id}");
    match follow(platform, io, &path, pace, adoption_ended).await {
        Ok((view, true)) if view["state"] == "joined" => {
            note(io, &format!("joined: server {}", text(&view["server"])));
            EXIT_OK
        }
        Ok((view, true)) => failed(
            io,
            &format!(
                "adoption {id} ended {} without joining",
                text(&view["state"])
            ),
        ),
        Ok((view, false)) => failed(
            io,
            &format!(
                "adoption {id} is still {}: follow it with `ever-one call accounts.adoptions.get '{{\"adoption\":\"{id}\"}}'`",
                text(&view["state"])
            ),
        ),
        Err(e) => failed(
            io,
            &format!(
                "following adoption {id}: {e:#}; read it again with `ever-one call accounts.adoptions.get '{{\"adoption\":\"{id}\"}}'`"
            ),
        ),
    }
}

/// An adoption that is over: joined, expired, released, or linked from another machine than the one
/// adopted (`mismatch`, which the table allows).
fn adoption_ended(state: &str) -> bool {
    matches!(state, "joined" | "expired" | "released" | "mismatch")
}

// ── ever-one import project ──────────────────────────────────────────────────────────────────

/// What `import project` was given to import.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// A project found in a connected account.
    Item(String),
    /// A platform's project file.
    File(PathBuf),
    /// An import planned before.
    Planned(String),
}

fn source_of(text: &str) -> Source {
    if text.starts_with("dsi_") {
        Source::Item(text.to_owned())
    } else if text.starts_with("aim_") {
        Source::Planned(text.to_owned())
    } else {
        Source::File(PathBuf::from(text))
    }
}

/// What `import project` reads before anything is sent: the source, the file, the values and the
/// key. No `Debug`: it holds values.
struct Request {
    source: Source,
    /// The project file, as the platform takes it.
    file: Option<Value>,
    values: Map<String, Value>,
    key: String,
    overrides: Map<String, Value>,
}

/// Reads the arguments of `import project` (the file, the one value from standard input unless
/// `--plan`). An error names a valid variable name at most, never a value or the key.
fn request(
    args: &ProjectArgs,
    stdin: Stdin<'_>,
    fresh: impl FnOnce() -> String,
) -> Result<Request, String> {
    let source = source_of(&args.source);
    let mut overrides = Map::new();
    for (name, value) in [
        ("project", &args.project),
        ("environment", &args.environment),
        ("resource", &args.resource),
        ("target", &args.target),
        ("ref", &args.reference),
    ] {
        if let Some(value) = value {
            overrides.insert(name.to_owned(), json!(value));
        }
    }
    let file = match (&source, &args.file) {
        (Source::Planned(_), Some(path)) | (Source::File(path), None) => Some(file_input(path)?),
        (Source::Planned(_) | Source::Item(_), None) => None,
        (_, Some(_)) => return Err("`--file` goes with an import planned before (`aim_…`)".into()),
    };
    if let Source::Planned(id) = &source {
        if !id_ok(id) {
            return Err(format!("`{id}` is not an import id (aim_…)"));
        }
        if !overrides.is_empty() {
            return Err(
                "an import planned before is applied as it was planned: plan it again (from its item or file) to change it".into(),
            );
        }
    }
    let values = given(
        &args.vars,
        "--var",
        variable_name_ok,
        "[A-Za-z_][A-Za-z0-9_]*, at most 128 characters",
        stdin,
        args.plan,
    )?
    .into_iter()
    .filter(|_| !args.plan)
    .map(|g| (g.name, Value::String(g.value)))
    .collect();
    let key = match &args.key {
        Some(k)
            if k.is_empty() || k.len() > KEY_MAX || !k.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            return Err(format!(
                "`--key` is 1 to {KEY_MAX} visible ASCII characters, without spaces"
            ));
        }
        Some(k) => k.clone(),
        None => fresh(),
    };
    Ok(Request {
        source,
        file,
        values,
        key,
        overrides,
    })
}

/// The plan as a person reads it: the source, what One will create, the variables (names, never
/// a value), the findings, what has no equivalent and what it will not do.
fn plan_lines(plan: &Value) -> Vec<String> {
    let source = &plan["source"];
    let flow = &plan["flow_input"];
    let mut lines = vec![format!(
        "import     {} ({})",
        text(&plan["import"]),
        text(&plan["state"])
    )];
    lines.push(if source["kind"] == "account_item" {
        format!(
            "source     {} {} ({})",
            text(&source["provider"]),
            text(&source["name"]),
            text(&source["item_key"])
        )
    } else {
        format!("source     file {}", text(&source["file_name"]))
    });
    lines.push(format!(
        "repository {} {}",
        text(&flow["repository"]),
        text(&flow["ref"])
    ));
    lines.push(format!("project    {}", text(&flow["project"])));
    if !flow["environment"].is_null() {
        lines.push(format!("env        {}", text(&flow["environment"])));
    }
    lines.push("What One will create:".to_owned());
    match plan["deploy_plan"]["operations"].as_array() {
        Some(operations) => lines.extend(operations.iter().map(|o| {
            format!(
                "  {} {}",
                text(&o["op"]),
                o["subject"].as_str().unwrap_or("")
            )
            .trim_end()
            .to_owned()
        })),
        None => {
            lines.push("  (the deploy flow could not plan it here: see the findings)".to_owned());
        }
    }
    let variables = plan["variables"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !variables.is_empty() {
        lines.push("Variables:".to_owned());
        for v in variables {
            let mut about = vec![if v["has_default"] == true {
                "has a default"
            } else {
                "needs a value"
            }];
            if v["secret_like"] == true {
                about.push("secret-like: give it as --var NAME=-");
            }
            lines.push(format!("  {} ({})", text(&v["name"]), about.join("; ")));
        }
        if plan["values_copyable"] == true {
            lines.push("  (the provider gives their values: --copy-values copies them)".to_owned());
        }
    }
    lines.extend(finding_lines(&plan["findings"]));
    let unmapped = plan["unmapped"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !unmapped.is_empty() {
        lines.push("No equivalent here:".to_owned());
        lines.extend(
            unmapped
                .iter()
                .map(|u| format!("  {}: {}", text(&u["feature"]), text(&u["detail"]))),
        );
    }
    let not_done = plan["not_done"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !not_done.is_empty() {
        lines.push("Will not do:".to_owned());
        lines.extend(not_done.iter().map(|n| format!("  {}", text(n))));
    }
    lines.push(format!("plan_hash  {}", text(&plan["plan_hash"])));
    lines
}

fn finding_lines(findings: &Value) -> Vec<String> {
    let findings = findings.as_array().map(Vec::as_slice).unwrap_or_default();
    if findings.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["Findings:".to_owned()];
    lines.extend(findings.iter().map(|f| {
        format!(
            "  {} {} {}: {}",
            text(&f["level"]),
            text(&f["code"]),
            text(&f["subject"]),
            text(&f["fix"])
        )
    }));
    lines
}

/// `ever-one import …` on the process's streams; the exit code.
pub(crate) async fn import(action: ImportAction) -> i32 {
    let ImportAction::Project(args) = action;
    let (mut stdout, mut stderr) = (std::io::stdout(), std::io::stderr());
    let terminal = std::io::stdin().is_terminal();
    let mut read = || read_capped(std::io::stdin().lock());
    let request = match request(
        &args,
        Stdin {
            terminal,
            read: &mut read,
        },
        fresh_key,
    ) {
        Ok(r) => r,
        Err(why) => {
            let _ = writeln!(stderr, "error: {why}; nothing was sent");
            return EXIT_ERROR;
        }
    };
    let platform = match Platform::from_env() {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e:#}; nothing was sent");
            return EXIT_ERROR;
        }
    };
    let mut answer = std::io::stdin().lock();
    let mut io = Io {
        out: &mut stdout,
        err: &mut stderr,
        terminal,
        answer: &mut answer,
    };
    project(&platform, &args, request, &mut io, Pace::default()).await
}

/// A new idempotency key.
fn fresh_key() -> String {
    format!("cli-{}", ulid::Ulid::new().to_string().to_lowercase())
}

/// Nothing was applied by this run (exit 1).
fn not_applied(io: &mut Io<'_>, why: &str) -> i32 {
    note(io, &format!("refused: {why}; nothing was applied"));
    EXIT_REFUSED
}

/// The plan to apply: made now from an item or a file, or the one an `aim_…` keeps (with its
/// state and flow).
async fn the_plan(platform: &Platform, request: &Request) -> Got {
    let got = match &request.source {
        Source::Planned(id) => {
            send(
                platform,
                Method::GET,
                &format!("/v1/accounts/imports/{id}"),
                None,
                None,
            )
            .await
        }
        Source::Item(item) => {
            let body = json!({ "item": item, "overrides": request.overrides });
            send(
                platform,
                Method::POST,
                "/v1/accounts/imports",
                Some(&body),
                None,
            )
            .await
        }
        Source::File(_) => {
            let body = json!({ "file": request.file, "overrides": request.overrides });
            send(
                platform,
                Method::POST,
                "/v1/accounts/imports",
                Some(&body),
                None,
            )
            .await
        }
    };
    match got {
        Got::Done(view) if matches!(request.source, Source::Planned(_)) => {
            // An import's view: its plan, with what it is now.
            let mut plan = view["plan"].clone();
            if !plan.is_object() {
                return Got::Failed(anyhow!("the import's view carried no plan"));
            }
            for (to, from) in [
                ("import", "id"),
                ("state", "state"),
                ("flow", "flow"),
                ("plan_hash", "plan_hash"),
                ("source_kind", "source_kind"),
            ] {
                plan[to] = view[from].clone();
            }
            Got::Done(plan)
        }
        other => other,
    }
}

/// `ever-one import project`: the plan, shown; a confirmation; the apply; the follow.
#[allow(
    clippy::too_many_lines,
    reason = "the command's steps, one after another, each with its ending"
)]
async fn project(
    platform: &Platform,
    args: &ProjectArgs,
    request: Request,
    io: &mut Io<'_>,
    pace: Pace,
) -> i32 {
    let plan = match the_plan(platform, &request).await {
        Got::Done(plan) => plan,
        Got::Refused(body) => return not_applied(io, &detail(&body)),
        Got::Failed(e) => return not_applied(io, &format!("{e:#}")),
    };
    let Some(id) = plan["import"]
        .as_str()
        .filter(|id| id_ok(id))
        .map(str::to_owned)
    else {
        return not_applied(io, "the platform's answer named no import");
    };
    // The plan comes first, as text or as it came; with `--json --yes` (nothing is asked) it is
    // printed once at the end, with the import, or before any ending that applies nothing, so a
    // refusal that says "see the findings" always has them printed.
    let ask_first = !(args.json && args.yes);
    if args.plan || ask_first {
        say(
            io,
            &if args.json {
                pretty(&plan)
            } else {
                plan_lines(&plan).join("\n")
            },
        );
    }
    let held_back = !(args.plan || ask_first);
    let not_applied = |io: &mut Io<'_>, why: &str| {
        if held_back {
            say(io, &pretty(&json!({ "plan": plan })));
        }
        not_applied(io, why)
    };
    let state = plan["state"].as_str().unwrap_or_default().to_owned();
    let resumed = state == "applying" && plan["flow"].is_null();
    match state.as_str() {
        "planned" => {}
        // `--plan` shows the plan and stops: it never follows.
        "applying" if args.plan => {
            note(
                io,
                &format!(
                    "import {id} is applying: follow it with `ever-one import project {id}`{}",
                    if resumed {
                        " (its apply stopped part way: send it again with the same key and values to finish it)"
                    } else {
                        ""
                    }
                ),
            );
            return EXIT_OK;
        }
        _ if resumed => note(
            io,
            "this import's apply stopped part way: applying it again with the same request finishes it",
        ),
        "applying" => return followed(platform, args, io, &id, &plan, pace).await,
        "applied" => {
            // Applied before: this run applies nothing, so a plan held back is printed now, with
            // the import's state and flow in it.
            if held_back {
                say(io, &pretty(&json!({ "plan": plan })));
            }
            note(
                io,
                &format!(
                    "import {id} is applied (deploy flow {})",
                    text(&plan["flow"])
                ),
            );
            return EXIT_OK;
        }
        "failed" => {
            return not_applied(
                io,
                &format!(
                    "import {id} failed (deploy flow {}): plan it again to import once more",
                    text(&plan["flow"])
                ),
            );
        }
        other => return not_applied(io, &format!("import {id} is `{other}`: plan it again")),
    }
    if args.plan {
        return if plan["blocked"] == true {
            not_applied(io, "the plan has a blocker (see the findings)")
        } else {
            EXIT_OK
        };
    }
    if plan["blocked"] == true && !resumed {
        return not_applied(io, "the plan has a blocker (see the findings)");
    }
    if plan["source"]["kind"] == "project_file" && request.file.is_none() {
        return not_applied(
            io,
            "this import is a project file's: give the file again with `--file FILE` (it is never kept)",
        );
    }
    let question = format!(
        "Import and deploy {} as shown? Nothing at the source changes.",
        text(&plan["flow_input"]["project"])
    );
    match confirmed(io, args.yes, &question) {
        Ok(true) => {}
        Ok(false) => return not_applied(io, "not confirmed"),
        Err(why) => return not_applied(io, why),
    }
    let mut body = json!({ "plan_hash": plan["plan_hash"] });
    if !request.values.is_empty() {
        body["values"] = Value::Object(request.values);
    }
    if args.copy_values {
        body["copy_values"] = json!(true);
    }
    if let Some(file) = request.file {
        body["file"] = file;
    }
    note(io, &format!("key        {}", request.key));
    let path = format!("/v1/accounts/imports/{id}/apply");
    match send(
        platform,
        Method::POST,
        &path,
        Some(&body),
        Some(&request.key),
    )
    .await
    {
        Got::Done(_) => {}
        Got::Refused(problem) => {
            let reason = problem["reason"].as_str().unwrap_or_default();
            if reason == "plan_changed" && problem["plan"].is_object() {
                if args.json {
                    say(io, &pretty(&json!({ "plan": problem["plan"] })));
                } else {
                    say(io, "The plan changed since it was shown; the new plan:");
                    say(io, &plan_lines(&problem["plan"]).join("\n"));
                }
                // The new plan is what was printed: not the one shown before.
                return self::not_applied(
                    io,
                    &format!(
                        "{}; review it, then run `ever-one import project {id}` to apply it",
                        detail(&problem)
                    ),
                );
            }
            if reason == "plan_blocked" {
                if args.json {
                    let shown = if held_back {
                        json!({ "plan": plan, "findings": problem["findings"] })
                    } else {
                        json!({ "findings": problem["findings"] })
                    };
                    say(io, &pretty(&shown));
                    return self::not_applied(io, &detail(&problem));
                }
                let lines = finding_lines(&problem["findings"]);
                if !lines.is_empty() {
                    say(io, &lines.join("\n"));
                }
            }
            return not_applied(io, &detail(&problem));
        }
        Got::Failed(e) => {
            return failed(
                io,
                &format!(
                    "{e:#}; the apply may have started: run `ever-one import project {id} --key {}` with the same values to finish it",
                    request.key
                ),
            );
        }
    }
    followed(platform, args, io, &id, &plan, pace).await
}

/// Follows import `id` until it is applied or failed; the exit code.
async fn followed(
    platform: &Platform,
    args: &ProjectArgs,
    io: &mut Io<'_>,
    id: &str,
    plan: &Value,
    pace: Pace,
) -> i32 {
    let path = format!("/v1/accounts/imports/{id}");
    let (view, ended) = match follow(platform, io, &path, pace, |s| {
        matches!(s, "applied" | "failed")
    })
    .await
    {
        Ok(got) => got,
        Err(e) => {
            return failed(
                io,
                &format!(
                    "following import {id}: {e:#}; follow it again with `ever-one import project {id}`"
                ),
            );
        }
    };
    if args.json {
        let shown = if args.yes {
            json!({ "plan": plan, "import": view })
        } else {
            json!({ "import": view })
        };
        say(io, &pretty(&shown));
    }
    match (ended, view["state"].as_str()) {
        (true, Some("applied")) => {
            if !args.json {
                say(
                    io,
                    &format!(
                        "applied    {} (deploy flow {})",
                        text(&view["project"]),
                        text(&view["flow"])
                    ),
                );
            }
            EXIT_OK
        }
        (true, _) => failed(
            io,
            &format!(
                "import {id} failed: its deploy flow {} did not end deployed (`ever-one call deploy-flow.get '{{\"flow\":\"{}\"}}'`)",
                text(&view["flow"]),
                text(&view["flow"])
            ),
        ),
        (false, _) => failed(
            io,
            &format!(
                "import {id} is still {}: follow it with `ever-one import project {id}`",
                text(&view["state"])
            ),
        ),
    }
}

/// The parser's refusal of `ever-one accounts …` or `ever-one import …` (`command`), said without
/// the text of any argument given: a mis-split `--field NAME value` or `--var NAME value` makes the
/// value an argument of its own, which clap's own message repeats (as `ever-one deploy`'s refusal).
pub(crate) fn usage_error(e: &clap::Error, command: &str) -> String {
    use clap::error::ErrorKind;
    let what = match e.kind() {
        ErrorKind::UnknownArgument => {
            "an argument it does not take (a `--field` or `--var` is one argument: `NAME=value`, \
             or `NAME=-` with the value piped in)"
        }
        ErrorKind::InvalidSubcommand | ErrorKind::MissingSubcommand => "no command it knows",
        ErrorKind::MissingRequiredArgument => "too few arguments",
        ErrorKind::ArgumentConflict => "arguments it does not take together",
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => "a value it does not take",
        _ => "arguments it does not take",
    };
    let command = if command == "import" {
        "import"
    } else {
        "accounts"
    };
    format!(
        "error: `ever-one {command}` was given {what}; no argument is repeated here, so no value \
         shows: see `ever-one {command} --help`"
    )
}

// ── test support ─────────────────────────────────────────────────────────────────────────────

/// `ever-one accounts …` or `ever-one import …` as a test runs it: the command line (without the
/// binary's name), parsed as the binary parses it.
#[cfg(test)]
#[derive(Debug, clap::Parser)]
struct Line {
    #[command(subcommand)]
    command: Top,
}

#[cfg(test)]
#[derive(Debug, Subcommand)]
enum Top {
    Accounts {
        #[command(subcommand)]
        action: AccountsAction,
    },
    Import {
        #[command(subcommand)]
        action: ImportAction,
    },
}

/// Test support: runs `words` (`["accounts", "connect", …]`, `["import", "project", …]`) against
/// `platform`, with `stdin` piped (never a terminal) and follows that read every `every`; the
/// exit code, standard output and standard error.
#[cfg(test)]
pub(crate) async fn run_captured(
    platform: &Platform,
    words: &[&str],
    stdin: Option<&str>,
    every: std::time::Duration,
) -> (i32, String, String) {
    use clap::Parser as _;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let piped = stdin.map(str::to_owned);
    let mut read = move || {
        piped
            .clone()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
    };
    let pace = Pace {
        every,
        max: std::time::Duration::from_secs(120),
    };
    let mut answer: &[u8] = b"";
    let code = match Line::try_parse_from(std::iter::once("ever-one").chain(words.iter().copied()))
    {
        Err(e) => {
            let _ = writeln!(
                err,
                "{}",
                usage_error(&e, words.first().copied().unwrap_or(""))
            );
            EXIT_ERROR
        }
        Ok(Line {
            command: Top::Accounts { action },
        }) => match prepare(
            &action,
            Stdin {
                terminal: false,
                read: &mut read,
            },
        ) {
            Err(why) => {
                let _ = writeln!(err, "error: {why}");
                EXIT_ERROR
            }
            Ok(prepared) => {
                let mut io = Io {
                    out: &mut out,
                    err: &mut err,
                    terminal: false,
                    answer: &mut answer,
                };
                run_accounts(platform, action, prepared, &mut io, pace).await
            }
        },
        Ok(Line {
            command:
                Top::Import {
                    action: ImportAction::Project(args),
                },
        }) => match request(
            &args,
            Stdin {
                terminal: false,
                read: &mut read,
            },
            fresh_key,
        ) {
            Err(why) => {
                let _ = writeln!(err, "error: {why}; nothing was sent");
                EXIT_ERROR
            }
            Ok(request) => {
                let mut io = Io {
                    out: &mut out,
                    err: &mut err,
                    terminal: false,
                    answer: &mut answer,
                };
                project(platform, &args, request, &mut io, pace).await
            }
        },
    };
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    /// A standard input holding `text`, piped (`terminal: false`) or typed.
    fn input(text: Option<&str>) -> impl FnMut() -> std::io::Result<String> {
        let text = text.map(str::to_owned);
        move || {
            text.clone()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
        }
    }

    fn parsed(words: &[&str]) -> Top {
        Line::try_parse_from(std::iter::once("ever-one").chain(words.iter().copied()))
            .unwrap()
            .command
    }

    fn project_args(words: &[&str]) -> ProjectArgs {
        let mut line = vec!["import", "project"];
        line.extend_from_slice(words);
        match parsed(&line) {
            Top::Import {
                action: ImportAction::Project(args),
            } => args,
            Top::Accounts { .. } => unreachable!(),
        }
    }

    /// The fake provider as `accounts.providers` describes it.
    fn providers() -> Value {
        json!({ "providers": [{ "id": "fake", "title": "Fake", "family": "cloud",
            "methods": [
                { "method": "token", "fields": [
                    { "name": "account", "label": "Fake account", "secret": false },
                    { "name": "token", "label": "Token", "secret": true } ] },
                { "method": "key_pair", "fields": [
                    { "name": "account", "label": "Fake account", "secret": false },
                    { "name": "key_id", "label": "Key id", "secret": false },
                    { "name": "private_key", "label": "Private key", "secret": true } ] }
            ] }] })
    }

    fn connect_args(words: &[&str]) -> ConnectArgs {
        let mut line = vec!["accounts", "connect"];
        line.extend_from_slice(words);
        match parsed(&line) {
            Top::Accounts {
                action: AccountsAction::Connect(args),
            } => args,
            other => unreachable!("{other:?}"),
        }
    }

    /// A value given as an argument by mistake is never shown by the arguments' `Debug` (how many
    /// arguments there are is), nor by the parser's refusal of a mis-split `--field NAME value`.
    #[test]
    fn no_value_given_as_an_argument_is_shown() {
        let connect = connect_args(&[
            "fake",
            "--field",
            "token=s3cret-token",
            "--field",
            "account=small",
        ]);
        let shown = format!("{connect:?}");
        assert!(!shown.contains("s3cret-token"), "{shown}");
        assert!(shown.contains("fields: 2"), "{shown}");
        let project = project_args(&["dsi_x", "--var", "DATABASE_URL=postgres://u:pw@h/db"]);
        let shown = format!("{project:?}");
        assert!(!shown.contains("pw@h"), "{shown}");
        assert!(shown.contains("vars: 1"), "{shown}");
        // What is left of a value's own `=` (a value given without its name) is not shown.
        let connect = connect_args(&[
            "fake",
            "--field",
            "S3cret/Tok+en==",
            "--field",
            "account=small",
        ]);
        let shown = format!("{connect:?}");
        assert!(!shown.contains("S3cret"), "{shown}");
        let project = project_args(&["dsi_x", "--var", "pass+w/rd=x", "--var", "PORT=8080"]);
        let shown = format!("{project:?}");
        assert!(
            !shown.contains("pass+w") && !shown.contains("8080"),
            "{shown}"
        );
        assert!(shown.contains("vars: 2"), "{shown}");
        // A value given without its name may itself read as `NAME=` (a base64 value's padding), so
        // no part of any argument is shown, names included: how many there are is.
        let project = project_args(&["dsi_x", "--var", "dGhpcyBpcyBhIHRlc3Q="]);
        let shown = format!("{project:?}");
        assert!(!shown.contains("dGhpcyBpcyBhIHRlc3Q"), "{shown}");
        assert!(shown.contains("vars: 1"), "{shown}");
        let connect = connect_args(&[
            "fake",
            "--field",
            "dGhpcyBpcyBhIHRlc3Q=",
            "--field",
            "account=small",
        ]);
        let shown = format!("{connect:?}");
        assert!(!shown.contains("dGhpcyBpcyBhIHRlc3Q"), "{shown}");
        assert!(shown.contains("fields: 2"), "{shown}");

        for (words, command) in [
            (
                vec![
                    "accounts",
                    "connect",
                    "fake",
                    "--field",
                    "token",
                    "s3cret-token",
                ],
                "accounts",
            ),
            (
                vec![
                    "import",
                    "project",
                    "dsi_x",
                    "--var",
                    "DATABASE_URL",
                    "s3cret-token",
                ],
                "import",
            ),
            (vec!["accounts", "s3cret-token"], "accounts"),
            (
                vec!["accounts", "list", "--limit", "s3cret-token"],
                "accounts",
            ),
        ] {
            let e = Line::try_parse_from(std::iter::once("ever-one").chain(words.iter().copied()))
                .unwrap_err();
            let said = usage_error(&e, command);
            assert!(!said.contains("s3cret-token"), "{said}");
            assert!(
                said.contains(&format!("ever-one {command} --help")),
                "{said}"
            );
        }
    }

    /// `NAME=-` reads the one value standard input holds, piped, its one line end dropped; a second
    /// `-`, a terminal, an empty input, a name twice and a bad name are refused, and no refusal
    /// repeats a value.
    #[test]
    fn a_value_comes_from_standard_input_once_and_piped() {
        let read_with = |args: &[&str], text: Option<&str>, terminal: bool| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let mut read = input(text);
            given(
                &args,
                "--field",
                field_name_ok,
                "lower-case",
                Stdin {
                    terminal,
                    read: &mut read,
                },
                false,
            )
        };
        let got = read_with(&["account=small", "token=-"], Some("tok-123\r\n"), false).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            (got[1].name.as_str(), got[1].value.as_str(), got[1].piped),
            ("token", "tok-123", true)
        );
        assert!(!got[0].piped);
        assert_eq!(
            read_with(&["token=-"], Some("a\nb\n"), false).unwrap()[0].value,
            "a\nb",
            "one line end"
        );

        for (args, text, terminal, says) in [
            (
                vec!["token=-", "account=-"],
                Some("x"),
                false,
                "only one value",
            ),
            (vec!["token=-"], Some("x"), true, "pipe it in"),
            (vec!["token=-"], Some("\n"), false, "held no value"),
            (vec!["token=a1", "token=b2"], None, false, "named twice"),
            (vec!["Token=s3cret"], None, false, "a `--field` name is"),
            (vec!["s3cret"], None, false, "NAME=VALUE"),
        ] {
            let Err(why) = read_with(&args, text, terminal) else {
                panic!("{args:?} was taken");
            };
            assert!(why.contains(says), "{args:?}: {why}");
            assert!(!why.contains("s3cret") && !why.contains("b2"), "{why}");
        }
        let long = "v".repeat(VALUE_MAX + 1);
        let Err(why) = read_with(&["token=-"], Some(&long), false) else {
            panic!("a value past the limit was taken");
        };
        assert!(why.contains("longer"), "{why}");
        // Not read at all when asked not to (`--plan`).
        let args = vec!["DATABASE_URL=-".to_owned()];
        let mut read = || -> std::io::Result<String> { panic!("standard input was read") };
        let got = given(
            &args,
            "--var",
            variable_name_ok,
            "a name",
            Stdin {
                terminal: false,
                read: &mut read,
            },
            true,
        )
        .unwrap();
        assert_eq!(got[0].value, "-");
    }

    /// The connect request is checked against the provider's description before anything is sent: a
    /// secret field only from standard input, every field of the method, none other; the refusals
    /// name fields, never a value. Control: the request carries the values by name.
    #[test]
    fn a_connect_is_checked_against_its_provider() {
        let field = |name: &str, value: &str, piped: bool| Given {
            name: name.to_owned(),
            value: value.to_owned(),
            piped,
        };
        let args = connect_args(&["fake", "--name", "mine"]);
        let body = connect_body(
            &args,
            vec![
                field("account", "small", false),
                field("token", "tok-123", true),
            ],
            &providers(),
        )
        .unwrap();
        assert_eq!(
            body,
            json!({ "provider": "fake", "name": "mine",
                    "fields": { "account": "small", "token": "tok-123" } })
        );

        for (args, fields, says) in [
            (
                connect_args(&["fake"]),
                vec![
                    field("account", "small", false),
                    field("token", "s3cret", false),
                ],
                "`token` is a secret",
            ),
            (
                connect_args(&["fake"]),
                vec![field("account", "small", false)],
                "also needs `token` (a secret",
            ),
            (
                connect_args(&["fake"]),
                vec![
                    field("account", "small", false),
                    field("token", "s3cret", true),
                    field("region", "x", false),
                ],
                "`region` is not a field of the token method",
            ),
            (
                connect_args(&["other"]),
                vec![],
                "no provider `other` here (this installation has: fake)",
            ),
            (
                connect_args(&["fake", "--method", "oauth"]),
                vec![],
                "connects with token, key_pair",
            ),
            (
                connect_args(&["fake", "--method", "key_pair"]),
                vec![
                    field("account", "small", false),
                    field("key_id", "k", false),
                ],
                "also needs `private_key`",
            ),
        ] {
            let why = connect_body(&args, fields, &providers()).unwrap_err();
            assert!(why.contains(says), "{why}");
            assert!(!why.contains("s3cret"), "{why}");
        }
    }

    /// `--ssh USER@HOST[:PORT]`, `USER@` (the server's public address) and an IPv6 address in
    /// brackets; what it refuses is said without repeating the text.
    #[test]
    fn an_ssh_target_is_read() {
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(
            ssh_target("root@203.0.113.7").unwrap(),
            ("root".into(), some("203.0.113.7"), None)
        );
        assert_eq!(
            ssh_target("ops@host.test:2222").unwrap(),
            ("ops".into(), some("host.test"), Some(2222))
        );
        assert_eq!(ssh_target("root@").unwrap(), ("root".into(), None, None));
        assert_eq!(
            ssh_target("root@[2001:db8::1]:22").unwrap(),
            ("root".into(), some("2001:db8::1"), Some(22))
        );
        assert_eq!(
            ssh_target("root@[2001:db8::1]").unwrap(),
            ("root".into(), some("2001:db8::1"), None)
        );
        for bad in [
            "s3cret-host",
            "@host",
            "root@host:0",
            "root@host:99999",
            "root@[2001:db8::1",
            "root@[::1]x",
        ] {
            let why = ssh_target(bad).unwrap_err();
            assert!(
                !why.contains("s3cret") && !why.contains("99999"),
                "{bad}: {why}"
            );
        }
    }

    /// The adoption request: `connect` without `--ssh`; with it, the key read from its file goes in
    /// `ssh.private_key` with the parts given, and nowhere else.
    #[test]
    fn an_adoption_request_carries_the_key_only_under_ssh() {
        let adopt_args = |words: &[&str]| {
            let mut line = vec!["accounts", "adopt"];
            line.extend_from_slice(words);
            match parsed(&line) {
                Top::Accounts {
                    action: AccountsAction::Adopt(args),
                } => args,
                other => unreachable!("{other:?}"),
            }
        };
        let plain = adopt_body(&adopt_args(&["dsi_1", "--yes"]), None).unwrap();
        assert_eq!(plain, json!({ "item": "dsi_1", "method": "connect" }));
        let args = adopt_args(&[
            "dsi_1",
            "--name",
            "web-1",
            "--ssh",
            "root@[2001:db8::1]:2222",
            "--key",
            "k.pem",
            "--host-key",
            "SHA256:abc",
            "--keep-key",
        ]);
        let body = adopt_body(&args, Some("PRIVATE".into())).unwrap();
        assert_eq!(
            body,
            json!({ "item": "dsi_1", "method": "ssh", "name": "web-1",
                    "ssh": { "user": "root", "host": "2001:db8::1", "port": 2222,
                             "private_key": "PRIVATE", "host_key": "SHA256:abc", "keep_key": true } })
        );
        // `--key` needs `--ssh`, and the other way round.
        for words in [
            vec!["accounts", "adopt", "dsi_1", "--key", "k.pem"],
            vec!["accounts", "adopt", "dsi_1", "--ssh", "root@"],
        ] {
            assert!(
                Line::try_parse_from(std::iter::once("ever-one").chain(words.iter().copied()))
                    .is_err()
            );
        }
    }

    /// What `import project` reads before it sends anything: the source by its prefix, the
    /// overrides under the platform's names, the values (none under `--plan`), the key; an import
    /// planned before takes no override, and `--file` goes with one only.
    #[test]
    fn an_import_request_is_read_before_anything_is_sent() {
        let read = |args: &ProjectArgs, text: Option<&str>| {
            let mut stdin = input(text);
            request(
                args,
                Stdin {
                    terminal: false,
                    read: &mut stdin,
                },
                || "cli-fresh".to_owned(),
            )
        };
        let args = project_args(&[
            "dsi_1",
            "--project",
            "web",
            "--env",
            "staging",
            "--resource",
            "api",
            "--ref",
            "main",
            "--var",
            "DATABASE_URL=-",
            "--var",
            "PLAIN=1",
        ]);
        let got = read(&args, Some("postgres://v\n")).unwrap();
        assert_eq!(got.source, Source::Item("dsi_1".into()));
        assert_eq!(
            Value::Object(got.overrides),
            json!({ "project": "web", "environment": "staging", "resource": "api", "ref": "main" })
        );
        assert_eq!(
            Value::Object(got.values),
            json!({ "DATABASE_URL": "postgres://v", "PLAIN": "1" })
        );
        assert_eq!(got.key, "cli-fresh");
        assert!(got.file.is_none());

        let planning = project_args(&["dsi_1", "--plan", "--var", "DATABASE_URL=-"]);
        assert!(
            read(&planning, None).unwrap().values.is_empty(),
            "no value under --plan"
        );
        let keyed = project_args(&["aim_1", "--key", "mine-1"]);
        let got = read(&keyed, None).unwrap();
        assert_eq!(
            (got.source, got.key.as_str()),
            (Source::Planned("aim_1".into()), "mine-1")
        );

        for (words, says) in [
            (vec!["aim_1", "--project", "x"], "applied as it was planned"),
            (
                vec!["dsi_1", "--file", "x.json"],
                "`--file` goes with an import planned before",
            ),
            (vec!["aim_1", "--key", "has space"], "`--key` is 1 to 255"),
            (vec!["./no-such-file.json"], "could not be read"),
        ] {
            let Err(why) = read(&project_args(&words), None) else {
                panic!("{words:?} was taken");
            };
            assert!(why.contains(says), "{words:?}: {why}");
        }
        assert_eq!(source_of("dsi_1"), Source::Item("dsi_1".into()));
        assert_eq!(source_of("aim_1"), Source::Planned("aim_1".into()));
        assert_eq!(source_of("./dsi_1"), Source::File(PathBuf::from("./dsi_1")));
    }

    /// The plan as a person reads it names variables, never a value, and says which need one.
    #[test]
    fn a_plan_shows_names_never_values() {
        let plan = json!({
            "import": "aim_1", "state": "planned", "plan_hash": "h1",
            "source": { "kind": "account_item", "provider": "fake", "name": "web", "item_key": "app.project:p-1" },
            "flow_input": { "repository": "fake.test:o/web", "ref": "main", "project": "web" },
            "deploy_plan": { "operations": [ { "op": "create_project", "subject": "web" },
                                             { "op": "set_variable", "subject": "DATABASE_URL" } ] },
            "variables": [ { "name": "DATABASE_URL", "secret_like": true, "has_default": false },
                           { "name": "PORT", "secret_like": false, "has_default": true } ],
            "values_copyable": true,
            "findings": [ { "level": "warning", "code": "x.y", "subject": "PORT", "fix": "check it" } ],
            "unmapped": [ { "feature": "cron", "detail": "no schedules here" } ],
            "not_done": [ "nothing at the source changes" ]
        });
        let text = plan_lines(&plan).join("\n");
        for part in [
            "source     fake web (app.project:p-1)",
            "repository fake.test:o/web main",
            "create_project web",
            "set_variable DATABASE_URL",
            "DATABASE_URL (needs a value; secret-like: give it as --var NAME=-)",
            "PORT (has a default)",
            "--copy-values",
            "warning x.y PORT: check it",
            "cron: no schedules here",
            "nothing at the source changes",
            "plan_hash  h1",
        ] {
            assert!(text.contains(part), "`{part}` is not in:\n{text}");
        }
    }

    #[test]
    fn a_query_is_encoded() {
        assert_eq!(query(&[("a", None)]), "");
        assert_eq!(
            query(&[
                ("provider", Some("fake".into())),
                ("cursor", Some("x y&z".into())),
                ("all", None)
            ]),
            "?provider=fake&cursor=x%20y%26z"
        );
    }

    // ── against a scripted platform ─────────────────────────────────────────────────────────

    use std::sync::Arc;

    const PREVIEW: &[&str] = &["accounts", "preview", "hetzner", "--token-stdin"];
    const PREVIEW_TOKEN: &str = "preview-credential-sentinel";

    #[test]
    fn preview_takes_only_a_piped_token_and_an_https_platform() {
        for args in [
            vec!["hetzner"],
            vec!["hetzner", "--token", PREVIEW_TOKEN],
            vec!["hetzner", "--token-stdin", PREVIEW_TOKEN],
            vec!["hetzner", "--token-stdin", "--field", "token=-"],
            vec![PREVIEW_TOKEN, "--token-stdin"],
        ] {
            let err =
                Line::try_parse_from(["ever-one", "accounts", "preview"].into_iter().chain(args))
                    .unwrap_err();
            assert!(!usage_error(&err, "accounts").contains(PREVIEW_TOKEN));
        }
        let Top::Accounts { action } = parsed(PREVIEW) else {
            panic!("expected an account preview");
        };
        let read = |value: &str, terminal| {
            prepare(
                &action,
                Stdin {
                    terminal,
                    read: &mut input(Some(value)),
                },
            )
        };
        assert!(read(PREVIEW_TOKEN, true).is_err());
        for value in ["", "\r\n", "a\nb", "two words", "a\t", "é", "a\0"] {
            assert!(read(value, false).is_err());
        }
        assert!(read(&"a".repeat(257), false).is_err());
        assert!(read(&"a".repeat(256), false).is_ok());
        assert!(!format!("{action:?}").contains(PREVIEW_TOKEN));
        for base in [
            "http://example.test",
            "https://user:pass@example.test",
            "https://example.test?query",
            "https://example.test#fragment",
        ] {
            assert!(Platform::for_preview(base, "test-key".into()).is_err());
        }
        assert!(Platform::for_preview("https://example.test", "test-key".into()).is_ok());
    }

    /// An injected loopback endpoint with the same redirect and retry policy as production.
    async fn one_preview(status: u16, reply: Value) -> (i32, String, String) {
        use axum::{
            Json, Router,
            http::{HeaderMap, StatusCode, header},
            routing::post,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route(
            "/v1/accounts/preview",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        headers[header::AUTHORIZATION],
                        "Bearer preview-platform-test-key"
                    );
                    assert!(!headers.contains_key("idempotency-key"));
                    assert_eq!(
                        body,
                        json!({"provider":"hetzner","fields":{"token":PREVIEW_TOKEN}})
                    );
                    (
                        StatusCode::from_u16(status).unwrap(),
                        [(header::LOCATION, "/v1/accounts/preview")],
                        Json(reply),
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let platform = Platform::preview_on_loopback(listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let result = run_captured(
            &platform,
            PREVIEW,
            Some(&format!("{PREVIEW_TOKEN}\r\n")),
            std::time::Duration::ZERO,
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        result
    }

    #[tokio::test]
    async fn preview_sends_one_request_and_only_prints_server_inventory() {
        let safe = json!({"mode":"preview","provider":"hetzner","items":[{
            "kind":"cloud.server","id":"123","name":"worker",
            "facts":{"region":"test-1","vcpus":4,"memory_gb":8}
        }]});
        let mut extra = safe.clone();
        extra["token"] = json!(PREVIEW_TOKEN);
        extra["items"][0]["fields"] = json!({"token":PREVIEW_TOKEN});
        extra["items"][0]["facts"]["metadata"] = json!({"secret":PREVIEW_TOKEN});
        let (code, out, err) = one_preview(200, extra).await;
        assert_eq!(code, EXIT_OK);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), safe);
        assert!(err.is_empty());
        for reflected in [
            json!(PREVIEW_TOKEN),
            json!("preview-platform-test-key"),
            json!({"secret":PREVIEW_TOKEN}),
        ] {
            let mut bad = safe.clone();
            bad["items"][0]["facts"]["status"] = reflected;
            let (code, out, err) = one_preview(200, bad).await;
            assert_eq!(code, EXIT_ERROR);
            assert!(out.is_empty());
            assert!(!err.contains(PREVIEW_TOKEN) && !err.contains("preview-platform-test-key"));
        }
        for (status, expected) in [(307, EXIT_ERROR), (429, EXIT_REFUSED), (503, EXIT_ERROR)] {
            let (code, out, err) = one_preview(status, json!({"detail":PREVIEW_TOKEN})).await;
            assert_eq!(code, expected);
            assert!(out.is_empty());
            assert!(!err.contains(PREVIEW_TOKEN));
        }
    }

    /// A platform that answers an import's routes from scripts: its view (`GET`, one answer after
    /// another, the last one kept), its plan and its apply; it counts the views read.
    struct Scripted {
        views: std::sync::Mutex<std::collections::VecDeque<(u16, Value)>>,
        reads: std::sync::atomic::AtomicUsize,
        applies: std::sync::atomic::AtomicUsize,
        plan: (u16, Value),
    }

    async fn scripted(views: Vec<(u16, Value)>, plan: (u16, Value)) -> (Platform, Arc<Scripted>) {
        use axum::{
            Json, Router,
            extract::State,
            http::StatusCode,
            routing::{get, post},
        };
        use std::sync::atomic::Ordering;
        let state = Arc::new(Scripted {
            views: std::sync::Mutex::new(views.into()),
            reads: std::sync::atomic::AtomicUsize::new(0),
            applies: std::sync::atomic::AtomicUsize::new(0),
            plan,
        });
        let code = |c: u16| StatusCode::from_u16(c).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let router = Router::new()
            .route(
                "/v1/accounts/imports/{id}",
                get(move |State(m): State<Arc<Scripted>>| async move {
                    m.reads.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = {
                        let mut views = m.views.lock().unwrap();
                        if views.len() > 1 {
                            views.pop_front().unwrap()
                        } else {
                            views.front().cloned().unwrap()
                        }
                    };
                    (code(status), Json(body))
                }),
            )
            .route(
                "/v1/accounts/imports",
                post(move |State(m): State<Arc<Scripted>>| async move {
                    (code(m.plan.0), Json(m.plan.1.clone()))
                }),
            )
            .route(
                "/v1/accounts/imports/{id}/apply",
                post(move |State(m): State<Arc<Scripted>>| async move {
                    m.applies.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({ "import": "aim_1", "state": "applying", "flow": "dfl_1" })),
                    )
                }),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (Platform::new(&base, "a-key".into()).unwrap(), state)
    }

    /// A plan document, blocked or not.
    fn plan_doc(blocked: bool) -> Value {
        json!({
            "source": { "kind": "account_item", "connection": "acc_1", "provider": "fake",
                        "item_key": "app.project:web", "name": "web" },
            "flow_input": { "project": "web", "repository": "https://example.com/web.git",
                            "ref": "main" },
            "variables": [],
            "findings": if blocked {
                json!([{ "code": "build.unknown", "level": "blocker", "subject": "build",
                         "fix": "set the build command" }])
            } else {
                json!([])
            },
            "unmapped": [],
            "deploy_plan": { "operations": [{ "op": "create_project", "subject": "web" }] },
            "blocked": blocked,
            "not_done": [],
            "values_copyable": false,
            "plan_hash": "h1",
        })
    }

    /// An import's view in `state`, with its plan.
    fn import_view(state: &str, flow: Option<&str>) -> (u16, Value) {
        (
            200,
            json!({ "id": "aim_1", "state": state, "flow": flow, "plan_hash": "h1",
                    "source_kind": "account_item", "project": "web", "plan": plan_doc(false) }),
        )
    }

    const QUICK: std::time::Duration = std::time::Duration::from_millis(5);

    /// Following an import, a `429` is the platform's (or a gateway's) limit, tried again as a
    /// `5xx` is; the import is followed to `applied`. Control: another refusal (`404`) ends the
    /// follow at once, and says how to follow it again.
    #[tokio::test]
    async fn following_an_import_rides_out_a_429_and_says_how_to_go_on() {
        let limited = (429, json!({ "detail": "too many requests" }));
        let (platform, m) = scripted(
            vec![
                import_view("planned", None),
                limited.clone(),
                limited,
                import_view("applied", Some("dfl_1")),
            ],
            (500, json!({})),
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["import", "project", "aim_1", "--yes"],
            None,
            QUICK,
        )
        .await;
        assert_eq!(code, EXIT_OK, "{out}\n{err}");
        assert!(
            out.contains("applied    web (deploy flow dfl_1)"),
            "{out}\n{err}"
        );
        assert_eq!(m.reads.load(std::sync::atomic::Ordering::SeqCst), 4);

        let (platform, _) = scripted(
            vec![
                import_view("planned", None),
                (404, json!({ "detail": "not_found: no such import" })),
            ],
            (500, json!({})),
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["import", "project", "aim_1", "--yes"],
            None,
            QUICK,
        )
        .await;
        assert_eq!(code, EXIT_ERROR, "{out}\n{err}");
        assert!(
            err.contains("follow it again with `ever-one import project aim_1`"),
            "{err}"
        );
    }

    /// An adoption linked from another machine (`mismatch`) is over, as joined, expired and
    /// released are; one waiting is not.
    #[test]
    fn an_adoption_ends_at_mismatch_too() {
        for state in ["joined", "expired", "released", "mismatch"] {
            assert!(adoption_ended(state), "{state}");
        }
        for state in ["waiting_link", "bootstrapping", ""] {
            assert!(!adoption_ended(state), "{state}");
        }
    }

    /// With `--json --yes` a blocked plan is printed before the refusal that says to see its
    /// findings; and `--plan` on an import that is applying shows the plan and stops, without
    /// following it. Controls: an unblocked plan with `--json --yes` is applied and printed once,
    /// with the import; and without `--plan` the applying import is followed.
    #[tokio::test]
    async fn a_refused_plan_is_printed_and_plan_never_follows() {
        let mut blocked = plan_doc(true);
        blocked["import"] = json!("aim_1");
        blocked["state"] = json!("planned");
        let (platform, m) = scripted(vec![import_view("planned", None)], (200, blocked)).await;
        let (code, out, err) = run_captured(
            &platform,
            &["import", "project", "dsi_web", "--json", "--yes"],
            None,
            QUICK,
        )
        .await;
        assert_eq!(code, EXIT_REFUSED, "{out}\n{err}");
        assert!(err.contains("see the findings"), "{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(doc["plan"]["findings"][0]["code"], "build.unknown", "{doc}");
        assert_eq!(m.applies.load(std::sync::atomic::Ordering::SeqCst), 0);

        let mut open = plan_doc(false);
        open["import"] = json!("aim_1");
        open["state"] = json!("planned");
        let (platform, m) =
            scripted(vec![import_view("applied", Some("dfl_1"))], (200, open)).await;
        let (code, out, err) = run_captured(
            &platform,
            &["import", "project", "dsi_web", "--json", "--yes"],
            None,
            QUICK,
        )
        .await;
        assert_eq!(code, EXIT_OK, "the control: {out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(doc["plan"]["plan_hash"], "h1", "{doc}");
        assert_eq!(doc["import"]["state"], "applied", "{doc}");
        assert_eq!(m.applies.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (platform, m) = scripted(
            vec![
                import_view("applying", Some("dfl_1")),
                import_view("applied", Some("dfl_1")),
            ],
            (500, json!({})),
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["import", "project", "aim_1", "--plan"],
            None,
            QUICK,
        )
        .await;
        assert_eq!(code, EXIT_OK, "{out}\n{err}");
        assert!(
            err.contains(
                "import aim_1 is applying: follow it with `ever-one import project aim_1`"
            ),
            "{err}"
        );
        assert!(out.contains("What One will create:"), "{out}");
        assert_eq!(
            m.reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no follow"
        );

        let (platform, m) = scripted(
            vec![
                import_view("applying", Some("dfl_1")),
                import_view("applied", Some("dfl_1")),
            ],
            (500, json!({})),
        )
        .await;
        let (code, _, err) =
            run_captured(&platform, &["import", "project", "aim_1"], None, QUICK).await;
        assert_eq!(code, EXIT_OK, "the control: {err}");
        assert_eq!(
            m.reads.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "followed"
        );
    }

    /// `--json --yes` on an import applied already prints its plan, with the import's state and
    /// flow, as every run that applies nothing does, and exits 0 (its standard output was empty).
    /// Control: nothing is applied.
    #[tokio::test]
    async fn json_yes_on_an_applied_import_prints_its_plan() {
        let (platform, m) = scripted(
            vec![import_view("applied", Some("dfl_1"))],
            (500, json!({})),
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["import", "project", "aim_1", "--json", "--yes"],
            None,
            QUICK,
        )
        .await;
        assert_eq!(code, EXIT_OK, "{out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(doc["plan"]["state"], "applied", "{doc}");
        assert_eq!(doc["plan"]["flow"], "dfl_1", "{doc}");
        assert_eq!(doc["plan"]["plan_hash"], "h1", "{doc}");
        assert_eq!(m.applies.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}
