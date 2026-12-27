//! `ever-one notifications …` (spec 038 / H17 §3.7 item 28): a team's notification channels and
//! rules on a running platform, through `/v1/actions` as the API key's account (`ONE_URL`,
//! `ONE_API_KEY`), the registry the console, the assistant and MCP use. Credentials are shown
//! masked. Exit codes: 0 done, 1 refused, 2 an error.

use std::io::{Read as _, Write as _};

use anyhow::Context as _;
use clap::Subcommand;
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// `ever-one notifications`.
#[derive(Debug, Subcommand)]
pub(crate) enum NotificationsAction {
    /// The team's channels: where notices go.
    Channels {
        #[command(subcommand)]
        action: ChannelsAction,
    },
    /// The team's rules: which notices go to which channels.
    Rules {
        #[command(subcommand)]
        action: RulesAction,
    },
    /// Your own notification preferences.
    Prefs {
        #[command(subcommand)]
        action: PrefsAction,
    },
    /// The team's delivery log, newest first.
    Log {
        /// One channel's deliveries (`nch_…`).
        #[arg(long)]
        channel: Option<String>,
        /// One status: `pending`, `sent`, `failed`, `suppressed`, `grouped` or `held`.
        #[arg(long)]
        status: Option<String>,
        /// At most this many (1 to 200, 50 by default).
        #[arg(long)]
        limit: Option<i64>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send a sent, failed or suppressed delivery again from its first attempt.
    Replay {
        /// The delivery's id (`dlv_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send a sample notice through a channel now and show what its service answered.
    Test {
        /// The channel's id (`nch_…`).
        id: String,
        /// A sample of this event (default: a failed deployment).
        #[arg(long)]
        event: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ever-one notifications channels`.
#[derive(Debug, Subcommand)]
pub(crate) enum ChannelsAction {
    /// List the channels (credentials masked).
    List {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a channel of a kind (`slack`, `email`, `webhook`, …).
    Add {
        /// The kind.
        kind: String,
        /// Its name.
        name: String,
        /// Its configuration as JSON, credentials included (`-` reads it from standard input,
        /// which keeps a credential out of the shell's history).
        #[arg(long)]
        config: Option<String>,
        /// An email channel's fixed address (repeatable); each is sent a confirmation link.
        #[arg(long = "address", value_name = "EMAIL")]
        addresses: Vec<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change a channel's name or configuration (a credential left out stays as it was).
    Update {
        /// The channel's id (`nch_…`).
        id: String,
        /// Its new name.
        #[arg(long)]
        name: Option<String>,
        /// Its new configuration as JSON (`-` reads standard input).
        #[arg(long)]
        config: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn a channel on again, whatever failed before.
    Enable {
        /// The channel's id (`nch_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn a channel off.
    Disable {
        /// The channel's id (`nch_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete a channel (it leaves every rule).
    Remove {
        /// The channel's id (`nch_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ever-one notifications rules`.
#[derive(Debug, Subcommand)]
pub(crate) enum RulesAction {
    /// List the rules.
    List {
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a rule.
    Add {
        /// Its name.
        name: String,
        /// A channel it sends to (`nch_…`, repeatable, at least one).
        #[arg(long = "channel", value_name = "ID", required = true)]
        channels: Vec<String>,
        /// A category it takes (`deployments`, repeatable).
        #[arg(long = "category")]
        categories: Vec<String>,
        /// An event it takes (`deployment.*`, repeatable).
        #[arg(long = "event")]
        events: Vec<String>,
        /// The least severity it takes (`info`, `warning`, `critical`).
        #[arg(long)]
        min_severity: Option<String>,
        /// A project it is limited to (`prj_…`, repeatable).
        #[arg(long = "project")]
        projects: Vec<String>,
        /// An environment it is limited to: an id, a name or a kind (repeatable).
        #[arg(long = "environment")]
        environments: Vec<String>,
        /// `immediate` (the default), `digest` or `both`.
        #[arg(long)]
        delivery: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn a rule on.
    Enable {
        /// The rule's id (`nrl_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn a rule off.
    Disable {
        /// The rule's id (`nrl_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete a rule.
    Remove {
        /// The rule's id (`nrl_…`).
        id: String,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `ever-one notifications prefs`.
#[derive(Debug, Subcommand)]
pub(crate) enum PrefsAction {
    /// Show your preferences.
    Show,
    /// Change your preferences: what is given replaces what was.
    Set {
        /// An event or category and its setting, `deployment.failed=mute` (`mute`, `in_app`,
        /// `in_app+email`, `+push`; repeatable). Given at all, these replace every setting.
        #[arg(long = "event", value_name = "EVENT=SETTING")]
        events: Vec<String>,
        /// A project whose notices you do not want (`prj_…`, repeatable). Given at all, these
        /// replace the muted projects.
        #[arg(long = "mute-project", value_name = "ID")]
        muted: Vec<String>,
        /// Your time zone (`Europe/Berlin`).
        #[arg(long)]
        timezone: Option<String>,
    },
}

/// How an answer is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Channels,
    Rules,
    Channel,
    Rule,
    Test,
    Removed,
    Prefs,
    Log,
    Replayed,
}

/// A configuration given as JSON text, or `-` for standard input.
fn config_of(
    raw: &str,
    stdin: &mut dyn FnMut() -> anyhow::Result<String>,
) -> anyhow::Result<Value> {
    let text = if raw == "-" { stdin()? } else { raw.to_owned() };
    let value: Value = serde_json::from_str(&text).context("`--config` is JSON")?;
    anyhow::ensure!(value.is_object(), "`--config` is a JSON object");
    Ok(value)
}

/// The action, its input, how its answer prints, and whether as JSON.
fn call(
    action: NotificationsAction,
    stdin: impl FnMut() -> anyhow::Result<String>,
) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        NotificationsAction::Test { id, event, json } => (
            "notifications.channels.test",
            json!({ "id": id, "event_type": event }),
            Shape::Test,
            json,
        ),
        NotificationsAction::Channels { action } => channels_call(action, stdin)?,
        NotificationsAction::Rules { action } => rules_call(action),
        NotificationsAction::Prefs { action } => prefs_call(action)?,
        NotificationsAction::Log {
            channel,
            status,
            limit,
            json,
        } => (
            "notifications.deliveries.list",
            json!({ "channel": channel, "status": status, "limit": limit }),
            Shape::Log,
            json,
        ),
        NotificationsAction::Replay { id, json } => (
            "notifications.deliveries.replay",
            json!({ "id": id }),
            Shape::Replayed,
            json,
        ),
    })
}

/// A non-empty list, as JSON.
fn list(v: &[String]) -> Option<Value> {
    (!v.is_empty()).then(|| json!(v))
}

/// `ever-one notifications channels …`.
fn channels_call(
    action: ChannelsAction,
    mut stdin: impl FnMut() -> anyhow::Result<String>,
) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        ChannelsAction::List { json } => (
            "notifications.channels.list",
            json!({}),
            Shape::Channels,
            json,
        ),
        ChannelsAction::Add {
            kind,
            name,
            config,
            addresses,
            json,
        } => {
            let mut input = Map::new();
            input.insert("kind".into(), json!(kind));
            input.insert("name".into(), json!(name));
            if let Some(raw) = config {
                input.insert("config".into(), config_of(&raw, &mut stdin)?);
            }
            if let Some(a) = list(&addresses) {
                input.insert("addresses".into(), a);
            }
            (
                "notifications.channels.create",
                Value::Object(input),
                Shape::Channel,
                json,
            )
        }
        ChannelsAction::Update {
            id,
            name,
            config,
            json,
        } => {
            let mut input = Map::new();
            input.insert("id".into(), json!(id));
            if let Some(name) = name {
                input.insert("name".into(), json!(name));
            }
            if let Some(raw) = config {
                input.insert("config".into(), config_of(&raw, &mut stdin)?);
            }
            (
                "notifications.channels.update",
                Value::Object(input),
                Shape::Channel,
                json,
            )
        }
        ChannelsAction::Enable { id, json } => (
            "notifications.channels.enable",
            json!({ "id": id, "enabled": true }),
            Shape::Channel,
            json,
        ),
        ChannelsAction::Disable { id, json } => (
            "notifications.channels.enable",
            json!({ "id": id, "enabled": false }),
            Shape::Channel,
            json,
        ),
        ChannelsAction::Remove { id, json } => (
            "notifications.channels.delete",
            json!({ "id": id }),
            Shape::Removed,
            json,
        ),
    })
}

/// `ever-one notifications rules …`.
fn rules_call(action: RulesAction) -> (&'static str, Value, Shape, bool) {
    match action {
        RulesAction::List { json } => ("notifications.rules.list", json!({}), Shape::Rules, json),
        RulesAction::Add {
            name,
            channels,
            categories,
            events,
            min_severity,
            projects,
            environments,
            delivery,
            json,
        } => {
            let mut matching = Map::new();
            let mut scope = Map::new();
            for (in_match, key, value) in [
                (true, "categories", list(&categories)),
                (true, "events", list(&events)),
                (false, "projects", list(&projects)),
                (false, "environments", list(&environments)),
            ] {
                let map = if in_match { &mut matching } else { &mut scope };
                if let Some(v) = value {
                    map.insert(key.into(), v);
                }
            }
            if let Some(s) = min_severity {
                matching.insert("min_severity".into(), json!(s));
            }
            let mut input = Map::new();
            input.insert("name".into(), json!(name));
            input.insert("channel_ids".into(), json!(channels));
            input.insert("match".into(), Value::Object(matching));
            input.insert("scope".into(), Value::Object(scope));
            if let Some(d) = delivery {
                input.insert("delivery".into(), json!(d));
            }
            (
                "notifications.rules.create",
                Value::Object(input),
                Shape::Rule,
                json,
            )
        }
        RulesAction::Enable { id, json } => (
            "notifications.rules.update",
            json!({ "id": id, "enabled": true }),
            Shape::Rule,
            json,
        ),
        RulesAction::Disable { id, json } => (
            "notifications.rules.update",
            json!({ "id": id, "enabled": false }),
            Shape::Rule,
            json,
        ),
        RulesAction::Remove { id, json } => (
            "notifications.rules.delete",
            json!({ "id": id }),
            Shape::Removed,
            json,
        ),
    }
}

/// `ever-one notifications prefs …`.
fn prefs_call(action: PrefsAction) -> anyhow::Result<(&'static str, Value, Shape, bool)> {
    Ok(match action {
        PrefsAction::Show => (
            "notifications.preferences.get",
            json!({}),
            Shape::Prefs,
            true,
        ),
        PrefsAction::Set {
            events,
            muted,
            timezone,
        } => {
            let mut input = Map::new();
            if !events.is_empty() {
                let mut per_event = Map::new();
                for pair in &events {
                    let (event, setting) =
                        pair.split_once('=').context("`--event` is EVENT=SETTING")?;
                    per_event.insert(event.into(), json!(setting));
                }
                input.insert("per_event".into(), Value::Object(per_event));
            }
            if let Some(m) = list(&muted) {
                input.insert("muted_projects".into(), m);
            }
            if let Some(zone) = timezone {
                input.insert("timezone".into(), json!(zone));
            }
            (
                "notifications.preferences.update",
                Value::Object(input),
                Shape::Prefs,
                true,
            )
        }
    })
}

fn log_line(d: &Value) -> String {
    format!(
        "{}  {:<10}  {:>2}  {:<16}  {:<24}  {}{}",
        text(d, "id"),
        text(d, "status"),
        d["attempts"],
        text(d, "channel"),
        text(d, "event_type"),
        text(d, "title"),
        d["last_error"]
            .as_str()
            .map_or_else(String::new, |e| format!("  ({e})"))
    )
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn channel_line(c: &Value) -> String {
    format!(
        "{}  {:<10}  {:<8}  {}",
        text(c, "id"),
        text(c, "kind"),
        text(c, "state"),
        text(c, "name")
    )
}

fn rule_line(r: &Value) -> String {
    let channels: Vec<&str> = r["channel_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    format!(
        "{}  {:<3}  {:<9}  {} -> {}",
        text(r, "id"),
        if r["enabled"] == true { "on" } else { "off" },
        text(r, "delivery"),
        text(r, "name"),
        channels.join(", ")
    )
}

fn render(shape: Shape, body: &Value) -> String {
    let all = |f: fn(&Value) -> String| {
        body.as_array()
            .map(|a| a.iter().map(f).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    };
    match shape {
        Shape::Channels => all(channel_line),
        Shape::Rules => all(rule_line),
        Shape::Channel => channel_line(body),
        Shape::Rule => rule_line(body),
        Shape::Test if body["ok"] == true => format!(
            "sent: status {}, {} ms",
            body["status"]
                .as_u64()
                .map_or_else(|| "-".into(), |s| s.to_string()),
            body["latency_ms"]
        ),
        Shape::Test => format!(
            "not sent: {} ({} ms)",
            text(body, "error"),
            body["latency_ms"]
        ),
        Shape::Removed => format!("deleted {}", text(body, "deleted")),
        Shape::Prefs => serde_json::to_string_pretty(body).unwrap_or_default(),
        Shape::Log => all(log_line),
        Shape::Replayed => format!("replaying {}", text(body, "replayed")),
    }
}

/// `ever-one notifications …`; the exit code.
pub(crate) async fn notifications(action: NotificationsAction) -> i32 {
    let outcome = async {
        let (name, input, shape, json) = call(action, || {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("read the configuration from standard input")?;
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
            // A test the service refused did not do what was asked.
            if shape == Shape::Test && body["ok"] != true {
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]
    use serde_json::json;

    use super::{ChannelsAction, NotificationsAction, RulesAction, Shape, call, render};

    #[test]
    fn each_command_calls_its_action() {
        let no_stdin = || anyhow::bail!("no standard input here");
        let (name, input, _, _) = call(
            NotificationsAction::Channels {
                action: ChannelsAction::Add {
                    kind: "slack".into(),
                    name: "ops".into(),
                    config: Some("-".into()),
                    addresses: Vec::new(),
                    json: false,
                },
            },
            || Ok(r#"{"url": "https://hooks.slack.com/services/T/B/x"}"#.to_owned()),
        )
        .unwrap();
        assert_eq!(name, "notifications.channels.create");
        assert_eq!(
            input,
            json!({ "kind": "slack", "name": "ops",
                    "config": { "url": "https://hooks.slack.com/services/T/B/x" } })
        );
        let (name, input, _, _) = call(
            NotificationsAction::Rules {
                action: RulesAction::Add {
                    name: "prod".into(),
                    channels: vec!["nch_1".into()],
                    categories: vec!["alerts".into()],
                    events: Vec::new(),
                    min_severity: Some("warning".into()),
                    projects: Vec::new(),
                    environments: vec!["production".into()],
                    delivery: None,
                    json: false,
                },
            },
            no_stdin,
        )
        .unwrap();
        assert_eq!(name, "notifications.rules.create");
        assert_eq!(
            input,
            json!({ "name": "prod", "channel_ids": ["nch_1"],
                    "match": { "categories": ["alerts"], "min_severity": "warning" },
                    "scope": { "environments": ["production"] } })
        );
        let (name, input, _, _) = call(
            NotificationsAction::Rules {
                action: RulesAction::Disable {
                    id: "nrl_1".into(),
                    json: false,
                },
            },
            no_stdin,
        )
        .unwrap();
        assert_eq!(
            (name, input),
            (
                "notifications.rules.update",
                json!({ "id": "nrl_1", "enabled": false })
            )
        );
        assert!(
            call(
                NotificationsAction::Channels {
                    action: ChannelsAction::Update {
                        id: "nch_1".into(),
                        name: None,
                        config: Some("[1]".into()),
                        json: false,
                    },
                },
                no_stdin,
            )
            .is_err(),
            "a configuration is an object"
        );
        let (name, input, _, _) = call(
            NotificationsAction::Prefs {
                action: super::PrefsAction::Set {
                    events: vec!["deployment.failed=mute".into()],
                    muted: Vec::new(),
                    timezone: Some("Europe/Berlin".into()),
                },
            },
            no_stdin,
        )
        .unwrap();
        assert_eq!(name, "notifications.preferences.update");
        assert_eq!(
            input,
            json!({ "per_event": { "deployment.failed": "mute" }, "timezone": "Europe/Berlin" })
        );
        assert_eq!(
            render(
                Shape::Test,
                &json!({ "ok": false, "error": "401 Unauthorized", "latency_ms": 12 })
            ),
            "not sent: 401 Unauthorized (12 ms)"
        );
    }
}
