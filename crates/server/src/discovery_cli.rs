//! `ever-one discover|adopt|adoptions|release` (spec 080 / H59 decision 27): what already runs at
//! the workspace's places, on a running platform, through `/v1/actions` as the API key's account
//! (`ONE_URL`, `ONE_API_KEY`): the same actions the routes under `/v1/discovery`, the assistant and
//! MCP run.
//!
//! - `ever-one discover` lists the places a workspace can scan; `ever-one discover <kind>/<id>`
//!   scans one now (read-only at the place); `discover items|item|scans|scan` read what scans
//!   found.
//! - `ever-one adopt <item>…` shows the plan first (the name each item gets, the verbs it will
//!   answer to, what changes where it runs: nothing) and adopts after a confirmation; `--yes`
//!   skips the question (a script's way), and without a terminal to ask on, `--yes` is required.
//! - `ever-one adoptions [--released]` lists adoptions; `ever-one release <adoption>` ends one
//!   (nothing at the place changes either), with the same confirmation.
//! - `ever-one adopted <status|logs|start|stop|restart|reload> <adoption>` operates an adopted
//!   item where it runs, through `POST /v1/discovery/adoptions/{id}/inspect` (reading) or
//!   `…/actions` (changing, with an `Idempotency-Key`, so running the same command again with
//!   the same `--request` is the same act). A changing verb asks first unless `--yes`.
//!
//! Exit codes as the rest of the CLI: 0 done, 1 refused (or not confirmed), 2 an error.

use std::io::{BufRead, IsTerminal as _, Write as _};

use anyhow::Context as _;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// What `ever-one adopted` asks of an adopted item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AdoptedVerb {
    /// How it is now.
    Status,
    /// Its newest log lines.
    Logs,
    /// Start it.
    Start,
    /// Stop it.
    Stop,
    /// Restart it.
    Restart,
    /// Make it re-read its configuration.
    Reload,
}

impl AdoptedVerb {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Logs => "logs",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Reload => "reload",
        }
    }

    /// It changes what runs (`discovery.act`); the others only read (`discovery.inspect`).
    const fn changes(self) -> bool {
        matches!(
            self,
            Self::Start | Self::Stop | Self::Restart | Self::Reload
        )
    }
}

/// `ever-one adopted`.
#[derive(Debug, Args)]
pub(crate) struct AdoptedArgs {
    /// `status` and `logs` read; `start`, `stop`, `restart` and `reload` change what runs.
    verb: AdoptedVerb,
    /// The adoption (`adp_…`).
    adoption: String,
    /// With `logs`: how many of the newest lines (1 to 2,000; the place's default otherwise).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=2000))]
    lines: Option<u32>,
    /// Change without asking.
    #[arg(long)]
    yes: bool,
    /// The act's name (its `Idempotency-Key`): the same name again is the same act, answered
    /// from its record instead of run twice. One is made when none is given, and printed.
    #[arg(long)]
    request: Option<String>,
    /// Print the JSON.
    #[arg(long)]
    json: bool,
}

/// `ever-one discover`.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct DiscoverArgs {
    #[command(subcommand)]
    what: Option<DiscoverWhat>,
    /// Scan this place now: `<kind>/<id>` (`kubernetes/tgt_…`, `node/tgt_…`). Without it, the
    /// places the workspace can scan are listed.
    place: Option<String>,
    /// Print the JSON.
    #[arg(long)]
    json: bool,
}

/// `ever-one discover <what>`.
#[derive(Debug, Subcommand)]
pub(crate) enum DiscoverWhat {
    /// List what scans found (present items unless `--gone`).
    Items {
        /// A source kind (`kubernetes`) or one place (`kubernetes/tgt_…`).
        #[arg(long)]
        source: Option<String>,
        /// An item kind (`container`, `k8s.workload`, …).
        #[arg(long)]
        kind: Option<String>,
        /// A role class (`app`, `database`, `cache`, …).
        #[arg(long)]
        class: Option<String>,
        /// `running`, `stopped`, `failed` or `unknown`.
        #[arg(long)]
        state: Option<String>,
        /// Only adopted items (`true`) or only the others (`false`).
        #[arg(long)]
        adopted: Option<bool>,
        /// Only items that went.
        #[arg(long)]
        gone: bool,
        /// Page size (at most 500).
        #[arg(long)]
        limit: Option<u32>,
        /// The `next` of the previous page.
        #[arg(long)]
        cursor: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one found item: facts, links, notes, history (JSON).
    Item {
        /// The item's id (`dsi_…`).
        id: String,
    },
    /// List the scans, newest first.
    Scans {
        /// A source kind or one place (`kubernetes/tgt_…`).
        #[arg(long)]
        source: Option<String>,
        /// `running`, `ok`, `partial` or `failed`.
        #[arg(long)]
        status: Option<String>,
        /// Page size (at most 500).
        #[arg(long)]
        limit: Option<u32>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one scan: each probe's report and the counts (JSON).
    Scan {
        /// The scan's id (`scn_…`).
        id: String,
    },
}

/// `ever-one adopt`.
#[derive(Debug, Args)]
pub(crate) struct AdoptArgs {
    /// The items to adopt (`dsi_…`, at most 200).
    #[arg(required = true, num_args = 1..)]
    items: Vec<String>,
    /// The name the resource gets instead of the item's own: `NAME` with one item, else
    /// `dsi_…=NAME` (repeat).
    #[arg(long = "name")]
    names: Vec<String>,
    /// The project the resources go to, by its slug; it must exist. Default, or `Imported` in any
    /// case: the project "Imported", made when missing.
    #[arg(long)]
    project: Option<String>,
    /// Their environment: a built-in one (production, preview, development), or one the project
    /// has (default: production).
    #[arg(long)]
    environment: Option<String>,
    /// Adopt without asking (the plan is still shown).
    #[arg(long)]
    yes: bool,
    /// Print the JSON (the plan and the adoptions).
    #[arg(long)]
    json: bool,
}

/// `ever-one adoptions`.
#[derive(Debug, Args)]
pub(crate) struct AdoptionsArgs {
    /// Released adoptions instead of active ones.
    #[arg(long)]
    released: bool,
    /// A source kind or one place (`kubernetes/tgt_…`).
    #[arg(long)]
    source: Option<String>,
    /// Page size (at most 500).
    #[arg(long)]
    limit: Option<u32>,
    /// The `next` of the previous page.
    #[arg(long)]
    cursor: Option<String>,
    /// Print the JSON.
    #[arg(long)]
    json: bool,
}

/// `ever-one release`.
#[derive(Debug, Args)]
pub(crate) struct ReleaseArgs {
    /// The adoption (`adp_…`).
    adoption: String,
    /// Release without asking.
    #[arg(long)]
    yes: bool,
    /// Print the JSON.
    #[arg(long)]
    json: bool,
}

/// How an answer is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Json,
    Sources,
    Scan,
    Items,
    Scans,
}

/// `<kind>/<id>` or `<kind>:<id>` → `(kind, id)`; a kind id holds neither character, so the
/// first one splits.
fn place(text: &str) -> Option<(&str, &str)> {
    let at = text.find(['/', ':'])?;
    let (kind, id) = (&text[..at], &text[at + 1..]);
    (!kind.is_empty() && !id.is_empty()).then_some((kind, id))
}

/// A `--source` as the actions take it (`kind` or `kind:id`).
fn source_filter(text: &str) -> String {
    place(text).map_or_else(|| text.to_owned(), |(kind, id)| format!("{kind}:{id}"))
}

fn put(input: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        input.insert(key.to_owned(), value);
    }
}

/// The action a `discover` runs: `(name, input, shape)`.
fn discover_call(args: DiscoverArgs) -> anyhow::Result<(&'static str, Value, Shape)> {
    let shape = |json: bool, table: Shape| if json { Shape::Json } else { table };
    Ok(match (args.what, args.place) {
        (None, None) => (
            "discovery.sources",
            json!({}),
            shape(args.json, Shape::Sources),
        ),
        (None, Some(text)) => {
            let (kind, id) = place(&text).ok_or_else(|| {
                anyhow::anyhow!("a place is `<kind>/<id>` (`kubernetes/tgt_…`), not `{text}`")
            })?;
            (
                "discovery.scan",
                json!({ "source_kind": kind, "source_id": id }),
                shape(args.json, Shape::Scan),
            )
        }
        (Some(what), _) => match what {
            DiscoverWhat::Items {
                source,
                kind,
                class,
                state,
                adopted,
                gone,
                limit,
                cursor,
                json,
            } => {
                let mut input = Map::new();
                put(
                    &mut input,
                    "source",
                    source.as_deref().map(|s| source_filter(s).into()),
                );
                put(&mut input, "kind", kind.map(Value::from));
                put(&mut input, "class", class.map(Value::from));
                put(&mut input, "state", state.map(Value::from));
                put(&mut input, "adopted", adopted.map(Value::from));
                put(&mut input, "gone", gone.then_some(Value::Bool(true)));
                put(&mut input, "limit", limit.map(Value::from));
                put(&mut input, "cursor", cursor.map(Value::from));
                (
                    "discovery.items.list",
                    Value::Object(input),
                    shape(json, Shape::Items),
                )
            }
            DiscoverWhat::Item { id } => {
                ("discovery.items.get", json!({ "item": id }), Shape::Json)
            }
            DiscoverWhat::Scans {
                source,
                status,
                limit,
                json,
            } => {
                let mut input = Map::new();
                put(
                    &mut input,
                    "source",
                    source.as_deref().map(|s| source_filter(s).into()),
                );
                put(&mut input, "status", status.map(Value::from));
                put(&mut input, "limit", limit.map(Value::from));
                (
                    "discovery.scans.list",
                    Value::Object(input),
                    shape(json, Shape::Scans),
                )
            }
            DiscoverWhat::Scan { id } => {
                ("discovery.scans.get", json!({ "scan": id }), Shape::Json)
            }
        },
    })
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        Value::Array(list) => {
            let words: Vec<String> = list.iter().map(text).collect();
            if words.is_empty() {
                "-".to_owned()
            } else {
                words.join(",")
            }
        }
        other => other.to_string(),
    }
}

/// The places, one per line.
fn sources_table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<12} {:<31} {:<7} {:<18} NAME",
        "KIND", "ID", "ONLINE", "LAST SCAN"
    )];
    for place in body["sources"].as_array().into_iter().flatten() {
        let last = &place["last_scan"];
        let scanned = if last.is_null() {
            "never".to_owned()
        } else {
            format!("{} {} items", text(&last["status"]), text(&last["items"]))
        };
        lines.push(format!(
            "{:<12} {:<31} {:<7} {:<18} {}",
            text(&place["kind"]),
            text(&place["id"]),
            text(&place["online"]),
            scanned,
            text(&place["name"])
        ));
    }
    for unavailable in body["unavailable"].as_array().into_iter().flatten() {
        lines.push(format!(
            "({} could not list its places)",
            text(&unavailable["kind"])
        ));
    }
    lines.join("\n")
}

/// A scan: its outcome, its counts, and each probe's report.
fn scan_summary(body: &Value) -> String {
    let mut lines = vec![format!(
        "scan {} of {}/{}: {}, {} items (found {}, changed {}, gone {}, back {})",
        text(&body["id"]),
        text(&body["source_kind"]),
        text(&body["source_id"]),
        text(&body["status"]),
        text(&body["items"]),
        text(&body["found"]),
        text(&body["changed"]),
        text(&body["gone"]),
        text(&body["back"]),
    )];
    if let Some(error) = body["error"].as_object() {
        lines.push(format!(
            "error: {} {}",
            text(error.get("reason").unwrap_or(&Value::Null)),
            text(error.get("detail").unwrap_or(&Value::Null))
        ));
    }
    lines.push(format!(
        "{:<16} {:<10} {:<6} NOTE",
        "PROBE", "STATUS", "ITEMS"
    ));
    for probe in body["probes"].as_array().into_iter().flatten() {
        lines.push(
            format!(
                "{:<16} {:<10} {:<6} {}",
                text(&probe["id"]),
                text(&probe["status"]),
                text(&probe["items"]),
                probe["note"].as_str().unwrap_or("")
            )
            .trim_end()
            .to_owned(),
        );
    }
    lines.join("\n")
}

/// Items, one per line, and the next page's cursor.
fn items_table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<14} {:<8} {:<10} {:<9} NAME",
        "ID", "KIND", "STATE", "CLASS", "ADOPTED"
    )];
    for item in body["items"].as_array().into_iter().flatten() {
        let class = item["role"]["product"]
            .as_str()
            .or_else(|| item["role"]["class"].as_str())
            .unwrap_or("-");
        lines.push(format!(
            "{:<31} {:<14} {:<8} {:<10} {:<9} {}",
            text(&item["id"]),
            text(&item["kind"]),
            text(&item["state"]),
            class,
            if item["adopted"] == true { "yes" } else { "no" },
            text(&item["name"])
        ));
    }
    if let Some(next) = body["next"].as_str() {
        lines.push(format!("next page: --cursor {next}"));
    }
    lines.join("\n")
}

/// Scans, one per line.
fn scans_table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<9} {:<6} {:<26} PLACE",
        "ID", "STATUS", "ITEMS", "STARTED"
    )];
    for scan in body["scans"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{:<31} {:<9} {:<6} {:<26} {}/{}",
            text(&scan["id"]),
            text(&scan["status"]),
            text(&scan["items"]),
            text(&scan["started_at"]),
            text(&scan["source_kind"]),
            text(&scan["source_id"])
        ));
    }
    lines.join("\n")
}

/// A plan, as a person reads it before confirming.
fn plan_text(plan: &Value) -> String {
    let mut lines = Vec::new();
    for p in plan["plans"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{}  {}  \"{}\"  ({}/{})",
            text(&p["item_id"]),
            text(&p["kind"]),
            text(&p["name"]),
            text(&p["source_kind"]),
            text(&p["source_id"])
        ));
        lines.push(format!(
            "  changes where it runs: {}",
            p["changes_at_place"].as_str().unwrap_or("nothing")
        ));
        lines.push(format!("  answers to: {}", text(&p["verbs"])));
        let missing: Vec<String> = p["missing"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| format!("{} ({})", text(&m["verb"]), text(&m["why"])))
            .collect();
        if !missing.is_empty() {
            lines.push(format!("  not yet: {}", missing.join(", ")));
        }
        if let Some(note) = p["verbs_note"].as_str() {
            lines.push(format!("  why: {note}"));
        }
        // What the place does not offer now, once per reason.
        let mut said: Vec<&str> = Vec::new();
        for detail in p["missing"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["detail"].as_str())
        {
            if !said.contains(&detail) {
                said.push(detail);
                lines.push(format!("  why: {detail}"));
            }
        }
        if p["includes"].as_array().is_some_and(|i| !i.is_empty()) {
            lines.push(format!("  comes with: {}", text(&p["includes"])));
        }
        if p["notes"].as_array().is_some_and(|n| !n.is_empty()) {
            lines.push(format!("  read first: {}", text(&p["notes"])));
        }
    }
    for r in plan["refused"].as_array().into_iter().flatten() {
        let mut line = format!(
            "{}  {}  cannot be adopted: {}",
            text(&r["item_id"]),
            text(&r["item"]),
            text(&r["reason"])
        );
        if let Some(detail) = r["detail"].as_str() {
            line.push_str(" (");
            line.push_str(detail);
            line.push(')');
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// Adoptions, one per line, and the next page's cursor.
fn adoptions_table(body: &Value) -> String {
    let mut lines = vec![format!(
        "{:<31} {:<20} {:<26} {:<16} NAME",
        "ID", "VERBS", "ADOPTED AT", "PLACE"
    )];
    let list = body["adoptions"].as_array();
    for a in list.into_iter().flatten() {
        let mut line = format!(
            "{:<31} {:<20} {:<26} {:<16} {}",
            text(&a["id"]),
            text(&a["verbs"]),
            text(&a["adopted_at"]),
            text(&a["source_kind"]),
            text(&a["name"])
        );
        if let Some(at) = a["released_at"].as_str() {
            line.push_str(" (released ");
            line.push_str(at);
            line.push(')');
        }
        lines.push(line);
        // Why its place will not act on it, or not carry out some of its verbs now.
        if let Some(why) = a["place_refused"].as_str() {
            lines.push(format!("  refused by its place: {why}"));
        }
        for not in a["not_offered"].as_array().into_iter().flatten() {
            lines.push(format!(
                "  not offered now: {} ({})",
                text(&not["verb"]),
                text(&not["why"])
            ));
        }
    }
    if let Some(next) = body["next"].as_str() {
        lines.push(format!("next page: --cursor {next}"));
    }
    lines.join("\n")
}

/// The `names` input of an adoption: `NAME` names the only item; `dsi_…=NAME` names one.
fn names_input(items: &[String], names: &[String]) -> anyhow::Result<Map<String, Value>> {
    let mut out = Map::new();
    for given in names {
        match given.split_once('=') {
            Some((id, name)) if id.starts_with("dsi_") => {
                out.insert(id.to_owned(), Value::from(name));
            }
            _ if items.len() == 1 => {
                out.insert(items[0].clone(), Value::from(given.as_str()));
            }
            _ => anyhow::bail!(
                "with several items, name each as `dsi_…=NAME` (`{given}` names none of them)"
            ),
        }
    }
    Ok(out)
}

/// Whether to go on: `--yes`, or a person answered yes on the terminal. Without a terminal to
/// ask on, nothing happens without `--yes`.
pub(crate) fn confirmed(
    yes: bool,
    terminal: bool,
    question: &str,
    answer: &mut impl BufRead,
    ask: &mut impl std::io::Write,
) -> Result<bool, &'static str> {
    if yes {
        return Ok(true);
    }
    if !terminal {
        return Err("pass --yes to go on without a question (no terminal to ask on)");
    }
    let _ = write!(ask, "{question} [y/N] ");
    let _ = ask.flush();
    let mut line = String::new();
    if answer.read_line(&mut line).is_err() {
        return Ok(false);
    }
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn print(text: &str) {
    let _ = writeln!(std::io::stdout(), "{text}");
}

fn refused(body: &Value) -> i32 {
    let detail = body["detail"]
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned);
    let _ = writeln!(std::io::stderr(), "refused: {detail}");
    EXIT_REFUSED
}

fn failed(error: &anyhow::Error) -> i32 {
    let _ = writeln!(std::io::stderr(), "error: {error:#}");
    EXIT_ERROR
}

fn pretty(body: &Value) -> String {
    serde_json::to_string_pretty(body).unwrap_or_default()
}

/// `ever-one discover …`; the exit code.
pub(crate) async fn discover(args: DiscoverArgs) -> i32 {
    let (name, input, shape) = match discover_call(args) {
        Ok(call) => call,
        Err(e) => return failed(&e),
    };
    match invoke(name, &input).await {
        Ok((true, body)) => {
            print(&match shape {
                Shape::Json => pretty(&body),
                Shape::Sources => sources_table(&body),
                Shape::Scan => scan_summary(&body),
                Shape::Items => items_table(&body),
                Shape::Scans => scans_table(&body),
            });
            EXIT_OK
        }
        Ok((false, body)) => refused(&body),
        Err(e) => failed(&e),
    }
}

/// `ever-one adopt …`: the plan, a confirmation, the adoption; the exit code.
pub(crate) async fn adopt(args: AdoptArgs) -> i32 {
    let names = match names_input(&args.items, &args.names) {
        Ok(names) => names,
        Err(e) => return failed(&e),
    };
    let plan = match invoke("discovery.plan", &json!({ "items": args.items })).await {
        Ok((true, plan)) => plan,
        Ok((false, body)) => return refused(&body),
        Err(e) => return failed(&e),
    };
    // The plan is shown before anything is asked; with `--json --yes` (nothing is asked) it is
    // printed once, with the adoptions.
    if let Some(shown) = plan_shown(args.json, args.yes, &plan) {
        print(&shown);
    }
    if plan["refused"].as_array().is_some_and(|r| !r.is_empty()) {
        if args.json && args.yes {
            print(&pretty(&json!({ "plan": plan })));
        }
        let _ = writeln!(
            std::io::stderr(),
            "refused: some items cannot be adopted (see above); nothing was adopted"
        );
        return EXIT_REFUSED;
    }
    let count = args.items.len();
    let question = format!(
        "Adopt {count} item{} as shown? Nothing changes where {} run{}.",
        if count == 1 { "" } else { "s" },
        if count == 1 { "it" } else { "they" },
        if count == 1 { "s" } else { "" },
    );
    let terminal = std::io::stdin().is_terminal();
    match confirmed(
        args.yes,
        terminal,
        &question,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    ) {
        Ok(true) => {}
        Ok(false) => {
            let _ = writeln!(std::io::stderr(), "nothing was adopted");
            return EXIT_REFUSED;
        }
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "refused: {why}");
            return EXIT_REFUSED;
        }
    }
    let mut input = Map::new();
    input.insert("items".into(), json!(args.items));
    if !names.is_empty() {
        input.insert("names".into(), Value::Object(names));
    }
    put(&mut input, "project", args.project.map(Value::from));
    put(&mut input, "environment", args.environment.map(Value::from));
    put(&mut input, "digest", plan.get("digest").cloned());
    match invoke("discovery.adopt", &Value::Object(input)).await {
        Ok((true, body)) => {
            print(&adopted_shown(args.json, args.yes, &plan, &body));
            EXIT_OK
        }
        Ok((false, body)) => refused(&body),
        Err(e) => failed(&e),
    }
}

/// What `ever-one adopt` prints before it asks: the plan, as text or (`--json`) as it came;
/// nothing with `--json --yes`, which prints the plan with the adoptions at the end.
fn plan_shown(json: bool, yes: bool, plan: &Value) -> Option<String> {
    match (json, yes) {
        (false, _) => Some(plan_text(plan)),
        (true, false) => Some(pretty(plan)),
        (true, true) => None,
    }
}

/// What `ever-one adopt` prints once it adopted.
fn adopted_shown(json: bool, yes: bool, plan: &Value, adopted: &Value) -> String {
    match (json, yes) {
        (false, _) => adoptions_table(adopted),
        (true, false) => pretty(&json!({ "adopted": adopted })),
        (true, true) => pretty(&json!({ "plan": plan, "adopted": adopted })),
    }
}

/// The input of `discovery.adoptions.list` for `ever-one adoptions`: the action lists adoptions
/// in force unless `active` is `false`.
fn adoptions_input(args: &AdoptionsArgs) -> Value {
    let mut input = Map::new();
    put(
        &mut input,
        "source",
        args.source.as_deref().map(|s| source_filter(s).into()),
    );
    put(
        &mut input,
        "active",
        args.released.then_some(Value::Bool(false)),
    );
    put(&mut input, "limit", args.limit.map(Value::from));
    put(&mut input, "cursor", args.cursor.clone().map(Value::from));
    Value::Object(input)
}

/// `ever-one adoptions …`; the exit code.
pub(crate) async fn adoptions(args: AdoptionsArgs) -> i32 {
    match invoke("discovery.adoptions.list", &adoptions_input(&args)).await {
        Ok((true, body)) => {
            print(&if args.json {
                pretty(&body)
            } else {
                adoptions_table(&body)
            });
            EXIT_OK
        }
        Ok((false, body)) => refused(&body),
        Err(e) => failed(&e),
    }
}

/// `ever-one release …`; the exit code.
pub(crate) async fn release(args: ReleaseArgs) -> i32 {
    let question = format!(
        "Release {}? Nothing changes where it runs; its history stays.",
        args.adoption
    );
    let terminal = std::io::stdin().is_terminal();
    match confirmed(
        args.yes,
        terminal,
        &question,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    ) {
        Ok(true) => {}
        Ok(false) => {
            let _ = writeln!(std::io::stderr(), "nothing was released");
            return EXIT_REFUSED;
        }
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "refused: {why}");
            return EXIT_REFUSED;
        }
    }
    match invoke("discovery.release", &json!({ "adoption": args.adoption })).await {
        Ok((true, body)) => {
            print(&if args.json {
                pretty(&body)
            } else {
                format!(
                    "released {} ({}), {}",
                    text(&body["id"]),
                    text(&body["key"]),
                    text(&body["released_at"])
                )
            });
            EXIT_OK
        }
        Ok((false, body)) => refused(&body),
        Err(e) => failed(&e),
    }
}

/// The request `ever-one adopted` sends: `(path, body, Idempotency-Key)`. Reading verbs go to
/// `…/inspect` (`discovery.inspect`); changing ones to `…/actions` (`discovery.act`), named by
/// `--request`, else by `fresh()`.
fn adopted_call(
    args: &AdoptedArgs,
    fresh: impl FnOnce() -> String,
) -> anyhow::Result<(String, Value, Option<String>)> {
    if args.lines.is_some() && args.verb != AdoptedVerb::Logs {
        anyhow::bail!("--lines goes with `logs`");
    }
    // An adoption id goes into a path as it is: letters, digits and `_` only.
    if args.adoption.is_empty()
        || args.adoption.len() > 64
        || !args
            .adoption
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        anyhow::bail!("`{}` is not an adoption id (adp_…)", args.adoption);
    }
    let mut body = json!({ "verb": args.verb.as_str() });
    if let Some(lines) = args.lines {
        body["args"] = json!({ "lines": lines });
    }
    Ok(if args.verb.changes() {
        let key = args.request.clone().unwrap_or_else(fresh);
        (
            format!("/v1/discovery/adoptions/{}/actions", args.adoption),
            body,
            Some(key),
        )
    } else {
        (
            format!("/v1/discovery/adoptions/{}/inspect", args.adoption),
            body,
            None,
        )
    })
}

/// `POST path` on a running platform as the API key's account (`ONE_URL`, `ONE_API_KEY`), with
/// an `Idempotency-Key` when given; the status and the body.
async fn post(path: &str, body: &Value, idempotency: Option<&str>) -> anyhow::Result<(u16, Value)> {
    let url = std::env::var("ONE_URL").context("ONE_URL is not set")?;
    let key = std::env::var("ONE_API_KEY").context("ONE_API_KEY is not set")?;
    let mut request = reqwest::Client::new()
        .post(format!("{}{path}", url.trim_end_matches('/')))
        .json(body)
        .bearer_auth(key);
    if let Some(name) = idempotency {
        request = request.header("Idempotency-Key", name);
    }
    let response = request.send().await.context("reach the platform")?;
    let status = response.status().as_u16();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

/// What the place answered, as text: the log's lines, or the state with since when.
fn adopted_text(verb: AdoptedVerb, answer: &Value) -> String {
    if let Some(lines) = answer["lines"].as_array() {
        return lines
            .iter()
            .map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join("\n");
    }
    match answer["state"].as_str() {
        Some(state) => {
            let mut out = format!("{}: {state}", verb.as_str());
            if let Some(since) = answer["since"].as_str() {
                out.push_str(" since ");
                out.push_str(since);
            }
            if let Some(detail) = answer["detail"].as_str() {
                out.push_str(" (");
                out.push_str(detail);
                out.push(')');
            }
            out
        }
        None => pretty(answer),
    }
}

/// A refusal as a person reads it; an act that was sent and not confirmed says what to do.
fn adopted_refusal(status: u16, answer: &Value, request: Option<&str>) -> String {
    let detail = answer["detail"]
        .as_str()
        .map_or_else(|| format!("the platform answered {status}"), str::to_owned);
    if answer["reason"] == "act_unconfirmed" {
        let again = request.map_or_else(String::new, |r| format!(" with --request {r}"));
        format!(
            "{detail} It may have run: look at `ever-one adopted status …` first; asking again{again} is the same act."
        )
    } else {
        detail
    }
}

/// `ever-one adopted …`; the exit code.
pub(crate) async fn adopted(args: AdoptedArgs) -> i32 {
    let (path, body, request) = match adopted_call(&args, || {
        format!("cli-{}", ulid::Ulid::new().to_string().to_lowercase())
    }) {
        Ok(call) => call,
        Err(e) => return failed(&e),
    };
    if args.verb.changes() {
        let question = format!(
            "{} {} where it runs? This changes what runs there.",
            args.verb.as_str(),
            args.adoption
        );
        let terminal = std::io::stdin().is_terminal();
        match confirmed(
            args.yes,
            terminal,
            &question,
            &mut std::io::stdin().lock(),
            &mut std::io::stderr(),
        ) {
            Ok(true) => {}
            Ok(false) => {
                let _ = writeln!(std::io::stderr(), "nothing was done");
                return EXIT_REFUSED;
            }
            Err(why) => {
                let _ = writeln!(std::io::stderr(), "refused: {why}");
                return EXIT_REFUSED;
            }
        }
    }
    if let Some(name) = &request {
        let _ = writeln!(std::io::stderr(), "request: {name}");
    }
    match post(&path, &body, request.as_deref()).await {
        Ok((status, answer)) if (200..300).contains(&status) => {
            print(&if args.json {
                pretty(&answer)
            } else {
                adopted_text(args.verb, &answer)
            });
            EXIT_OK
        }
        Ok((status, answer)) => {
            let _ = writeln!(
                std::io::stderr(),
                "refused: {}",
                adopted_refusal(status, &answer, request.as_deref())
            );
            EXIT_REFUSED
        }
        Err(e) => failed(&e),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::{Value, json};

    use super::{
        AdoptArgs, AdoptionsArgs, DiscoverArgs, Shape, adopted_shown, adoptions_input,
        adoptions_table, confirmed, discover_call, items_table, names_input, place, plan_shown,
        plan_text, scan_summary, sources_table,
    };

    #[derive(Debug, Parser)]
    struct Adopted {
        #[command(flatten)]
        args: super::AdoptedArgs,
    }

    fn adopted(words: &[&str]) -> Result<Adopted, clap::Error> {
        Adopted::try_parse_from(std::iter::once("adopted").chain(words.iter().copied()))
    }

    #[test]
    fn adopted_reads_through_inspect_and_changes_through_act_with_a_name() {
        let call = |words: &[&str]| {
            super::adopted_call(&adopted(words).unwrap().args, || "cli-fresh".to_owned())
        };
        // Reading verbs: `…/inspect`, never a key.
        let (path, body, key) = call(&["logs", "adp_1", "--lines", "50"]).unwrap();
        assert_eq!(path, "/v1/discovery/adoptions/adp_1/inspect");
        assert_eq!(body, json!({ "verb": "logs", "args": { "lines": 50 } }));
        assert_eq!(key, None);
        assert_eq!(
            call(&["status", "adp_1"]).unwrap().1,
            json!({ "verb": "status" })
        );
        // Changing verbs: `…/actions`, named.
        let (path, body, key) = call(&["restart", "adp_1", "--yes"]).unwrap();
        assert_eq!(path, "/v1/discovery/adoptions/adp_1/actions");
        assert_eq!(body, json!({ "verb": "restart" }));
        assert_eq!(key.as_deref(), Some("cli-fresh"));
        assert_eq!(
            call(&["stop", "adp_1", "--request", "stop-1"])
                .unwrap()
                .2
                .as_deref(),
            Some("stop-1"),
            "a retry with the same name is the same act"
        );
        // Refused before anything is sent.
        assert!(call(&["restart", "adp_1", "--lines", "5"]).is_err());
        assert!(call(&["status", "adp_1/../x"]).is_err());
        assert!(adopted(&["delete", "adp_1"]).is_err(), "not a verb");
        assert!(adopted(&["logs", "adp_1", "--lines", "0"]).is_err());
        assert!(adopted(&["logs", "adp_1", "--lines", "2001"]).is_err());
        // Which verbs change what runs.
        let changes: Vec<&str> = [
            super::AdoptedVerb::Status,
            super::AdoptedVerb::Logs,
            super::AdoptedVerb::Start,
            super::AdoptedVerb::Stop,
            super::AdoptedVerb::Restart,
            super::AdoptedVerb::Reload,
        ]
        .into_iter()
        .filter(|v| v.changes())
        .map(super::AdoptedVerb::as_str)
        .collect();
        assert_eq!(changes, ["start", "stop", "restart", "reload"]);
    }

    #[test]
    fn adopted_prints_the_places_answer_and_what_to_do_when_unconfirmed() {
        use super::{AdoptedVerb, adopted_refusal, adopted_text};
        assert_eq!(
            adopted_text(AdoptedVerb::Logs, &json!({ "lines": ["a", "b"] })),
            "a\nb"
        );
        assert_eq!(
            adopted_text(
                AdoptedVerb::Restart,
                &json!({ "state": "running", "since": "2026-11-13T10:00:00Z" })
            ),
            "restart: running since 2026-11-13T10:00:00Z"
        );
        let unconfirmed = adopted_refusal(
            504,
            &json!({ "reason": "act_unconfirmed", "detail": "the place did not confirm." }),
            Some("cli-1"),
        );
        assert!(unconfirmed.contains("may have run"), "{unconfirmed}");
        assert!(unconfirmed.contains("--request cli-1"));
        // The control: another refusal is its detail as it came.
        assert_eq!(
            adopted_refusal(
                422,
                &json!({ "reason": "verb_unavailable", "detail": "no." }),
                None
            ),
            "no."
        );
    }

    #[test]
    fn the_plan_is_shown_before_the_question_in_json_too() {
        let plan = json!({ "plans": [{ "item_id": "dsi_1", "name": "web" }], "refused": [],
                           "digest": "d1" });
        let adopted = json!({ "adoptions": [{ "id": "adp_1" }] });
        // Asked (no `--yes`): the plan comes first, as text or as JSON.
        assert!(plan_shown(false, false, &plan).unwrap().contains("dsi_1"));
        let json_first = plan_shown(true, false, &plan).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json_first).unwrap(),
            plan,
            "the plan as it came"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&adopted_shown(true, false, &plan, &adopted)).unwrap(),
            json!({ "adopted": adopted }),
            "not twice"
        );
        // Not asked (`--json --yes`): one document at the end with both.
        assert_eq!(plan_shown(true, true, &plan), None);
        assert_eq!(
            serde_json::from_str::<Value>(&adopted_shown(true, true, &plan, &adopted)).unwrap(),
            json!({ "plan": plan, "adopted": adopted })
        );
        assert!(
            plan_shown(false, true, &plan).is_some(),
            "text shows it always"
        );
    }

    #[derive(Debug, Parser)]
    struct Adoptions {
        #[command(flatten)]
        args: AdoptionsArgs,
    }

    #[test]
    fn adoptions_asks_for_active_ones_unless_released_ones_are_wanted() {
        let input = |words: &[&str]| {
            let parsed = Adoptions::try_parse_from(
                std::iter::once("adoptions").chain(words.iter().copied()),
            )
            .unwrap();
            adoptions_input(&parsed.args)
        };
        // The action's default is the adoptions in force.
        assert_eq!(input(&[]), json!({}));
        assert_eq!(
            input(&["--released", "--source", "kubernetes/tgt_1", "--limit", "5"]),
            json!({ "active": false, "source": "kubernetes:tgt_1", "limit": 5 })
        );
    }

    #[derive(Debug, Parser)]
    struct Discover {
        #[command(flatten)]
        args: DiscoverArgs,
    }

    #[derive(Debug, Parser)]
    struct Adopt {
        #[command(flatten)]
        args: AdoptArgs,
    }

    fn call(words: &[&str]) -> (&'static str, Value, Shape) {
        let parsed =
            Discover::try_parse_from(std::iter::once("discover").chain(words.iter().copied()))
                .unwrap();
        discover_call(parsed.args).unwrap()
    }

    #[test]
    fn discover_maps_to_the_discovery_actions() {
        assert_eq!(call(&[]), ("discovery.sources", json!({}), Shape::Sources));
        assert_eq!(call(&["--json"]).2, Shape::Json);
        assert_eq!(
            call(&["kubernetes/tgt_01"]),
            (
                "discovery.scan",
                json!({ "source_kind": "kubernetes", "source_id": "tgt_01" }),
                Shape::Scan
            )
        );
        assert_eq!(
            call(&["node:tgt_02"]).1,
            json!({ "source_kind": "node", "source_id": "tgt_02" })
        );
        assert_eq!(
            call(&[
                "items",
                "--source",
                "kubernetes/tgt_01",
                "--kind",
                "k8s.workload",
                "--gone"
            ]),
            (
                "discovery.items.list",
                json!({ "source": "kubernetes:tgt_01", "kind": "k8s.workload", "gone": true }),
                Shape::Items
            )
        );
        assert_eq!(
            call(&["item", "dsi_1"]),
            (
                "discovery.items.get",
                json!({ "item": "dsi_1" }),
                Shape::Json
            )
        );
        assert_eq!(call(&["scans", "--status", "ok"]).0, "discovery.scans.list");
        assert_eq!(call(&["scan", "scn_1"]).1, json!({ "scan": "scn_1" }));
        // A place without an id is refused before anything is sent.
        let parsed = Discover::try_parse_from(["discover", "kubernetes"]).unwrap();
        assert!(discover_call(parsed.args).is_err());
        assert_eq!(place("kubernetes/"), None);
    }

    #[test]
    fn connected_snapshot_filter_reads_the_named_account_as_json() {
        assert_eq!(
            call(&[
                "items",
                "--source",
                "account.digitalocean:acc_ID",
                "--kind",
                "cloud.snapshot",
                "--json"
            ]),
            (
                "discovery.items.list",
                json!({"source": "account.digitalocean:acc_ID", "kind": "cloud.snapshot"}),
                Shape::Json
            )
        );
    }

    #[test]
    fn adopt_takes_items_and_names_them_one_by_one() {
        let parsed = Adopt::try_parse_from(["adopt", "dsi_1", "dsi_2", "--yes"]).unwrap();
        assert_eq!(parsed.args.items, ["dsi_1", "dsi_2"]);
        assert!(parsed.args.yes);
        assert!(
            Adopt::try_parse_from(["adopt"]).is_err(),
            "at least one item"
        );
        let one = vec!["dsi_1".to_owned()];
        assert_eq!(
            Value::Object(names_input(&one, &["shop-web".into()]).unwrap()),
            json!({ "dsi_1": "shop-web" })
        );
        let two = vec!["dsi_1".to_owned(), "dsi_2".to_owned()];
        assert_eq!(
            Value::Object(names_input(&two, &["dsi_2=db".into()]).unwrap()),
            json!({ "dsi_2": "db" })
        );
        assert!(
            names_input(&two, &["shop".into()]).is_err(),
            "a bare name is ambiguous with two items"
        );
    }

    #[test]
    fn nothing_happens_without_a_yes() {
        let mut said = Vec::new();
        assert_eq!(
            confirmed(true, false, "Go?", &mut "".as_bytes(), &mut said),
            Ok(true)
        );
        assert!(said.is_empty(), "--yes asks nothing");
        assert!(confirmed(false, false, "Go?", &mut "y\n".as_bytes(), &mut said).is_err());
        assert_eq!(
            confirmed(false, true, "Go?", &mut "y\n".as_bytes(), &mut said),
            Ok(true)
        );
        assert_eq!(String::from_utf8(said).unwrap(), "Go? [y/N] ");
        for no in ["\n", "n\n", "nope\n", ""] {
            assert_eq!(
                confirmed(false, true, "Go?", &mut no.as_bytes(), &mut Vec::new()),
                Ok(false),
                "{no:?}"
            );
        }
    }

    #[test]
    fn a_plan_says_what_changes_what_it_answers_to_and_why_not_more() {
        let plan = json!({
            "plans": [{
                "item_id": "dsi_1", "item": "k8s.workload:shop/Deployment/web", "kind": "k8s.workload",
                "name": "web", "source_kind": "kubernetes", "source_id": "tgt_1", "effect": "none",
                "verbs": ["status"], "changes_at_place": "nothing",
                "missing": [{ "verb": "logs", "why": "source_cannot" }, { "verb": "restart", "why": "source_cannot" }],
                "verbs_note": "control of cluster workloads comes with the Kubernetes target",
                "notes": ["workload.degraded"]
            }],
            "refused": [
                { "item_id": "dsi_2", "item": "k8s.claim:shop/data", "kind": "k8s.claim", "reason": "not_adoptable" },
                { "item_id": "dsi_3", "item": "unit:sshd.service", "kind": "unit", "reason": "protected",
                  "detail": "a part of the host itself" }
            ],
            "digest": "abc"
        });
        let text = plan_text(&plan);
        assert!(
            text.contains("dsi_1  k8s.workload  \"web\"  (kubernetes/tgt_1)"),
            "{text}"
        );
        assert!(text.contains("changes where it runs: nothing"));
        assert!(text.contains("answers to: status"));
        assert!(text.contains("not yet: logs (source_cannot), restart (source_cannot)"));
        assert!(
            text.contains("why: control of cluster workloads comes with the Kubernetes target")
        );
        assert!(text.contains("read first: workload.degraded"));
        assert!(text.contains("dsi_2  k8s.claim:shop/data  cannot be adopted: not_adoptable"));
        // What may never be adopted says why, up front.
        assert!(
            text.contains(
                "dsi_3  unit:sshd.service  cannot be adopted: protected (a part of the host itself)"
            ),
            "{text}"
        );
    }

    /// A plan at a place whose verbs are its own says what it does not offer now, and what would
    /// allow it, once.
    #[test]
    fn a_plan_says_what_its_place_does_not_offer_and_what_would_allow_it() {
        let allow = "Control of adopted things is off on this server.";
        let plan = json!({
            "plans": [{
                "item_id": "dsi_1", "item": "container:web", "kind": "container", "name": "web",
                "source_kind": "node", "source_id": "tgt_1", "verbs": ["status", "logs"],
                "missing": [
                    { "verb": "start", "why": "not_offered", "detail": allow },
                    { "verb": "stop", "why": "not_offered", "detail": allow }
                ]
            }],
            "refused": [], "digest": "abc"
        });
        let text = plan_text(&plan);
        assert!(text.contains("answers to: status,logs"), "{text}");
        assert!(
            text.contains("not yet: start (not_offered), stop (not_offered)"),
            "{text}"
        );
        assert_eq!(text.matches(allow).count(), 1, "{text}");
    }

    #[test]
    fn answers_render_as_tables() {
        let sources = sources_table(&json!({
            "sources": [
                { "kind": "kubernetes", "id": "tgt_1", "name": "lab", "online": true,
                  "last_scan": { "status": "ok", "items": 12 } },
                { "kind": "node", "id": "tgt_2", "name": "box", "online": false, "last_scan": null }
            ],
            "unavailable": [{ "kind": "account.x", "reason": "source_failed" }]
        }));
        let lines: Vec<&str> = sources.lines().collect();
        assert!(lines[1].starts_with("kubernetes") && lines[1].contains("ok 12 items"));
        assert!(lines[1].ends_with("lab"));
        assert!(lines[2].contains("never"));
        assert!(lines[3].contains("account.x could not list"));

        let scan = scan_summary(&json!({
            "id": "scn_1", "source_kind": "kubernetes", "source_id": "tgt_1", "status": "ok",
            "items": 9, "found": 9, "changed": 0, "gone": 0, "back": 0, "error": null,
            "probes": [{ "id": "k8s.jobs", "status": "skipped", "items": 0,
                         "note": "the credential may not list cronjobs.batch" }]
        }));
        assert!(scan.starts_with("scan scn_1 of kubernetes/tgt_1: ok, 9 items (found 9"));
        assert!(scan.contains("k8s.jobs") && scan.contains("may not list cronjobs.batch"));

        let items = items_table(&json!({
            "items": [{ "id": "dsi_1", "kind": "database", "state": "running", "name": "pg",
                        "role": { "class": "database", "product": "postgres" }, "adopted": true }],
            "next": "6162"
        }));
        let row = items.lines().nth(1).unwrap();
        assert!(
            row.contains("postgres") && row.contains("yes") && row.ends_with("pg"),
            "{row}"
        );
        assert!(items.ends_with("next page: --cursor 6162"));

        let adoptions = adoptions_table(&json!({ "adoptions": [{
            "id": "adp_1", "verbs": ["status"], "adopted_at": "2026-11-13T10:00:00Z",
            "source_kind": "kubernetes", "name": "web", "released_at": "2026-11-13T11:00:00Z"
        }], "next": null }));
        let row = adoptions.lines().nth(1).unwrap();
        assert!(row.starts_with("adp_1") && row.contains("status"), "{row}");
        assert!(
            row.ends_with("web (released 2026-11-13T11:00:00Z)"),
            "{row}"
        );
        // Why its place will not act on it, and what it does not offer.
        let refused = adoptions_table(&json!({ "adoptions": [{
            "id": "adp_2", "verbs": ["status"], "adopted_at": "2026-11-13T10:00:00Z",
            "source_kind": "node", "name": "sshd",
            "place_refused": "a part of the host itself",
            "not_offered": [{ "verb": "stop", "why": "Control of adopted things is off." }]
        }], "next": null }));
        assert!(
            refused.contains("  refused by its place: a part of the host itself"),
            "{refused}"
        );
        assert!(
            refused.contains("  not offered now: stop (Control of adopted things is off.)"),
            "{refused}"
        );
    }
}
