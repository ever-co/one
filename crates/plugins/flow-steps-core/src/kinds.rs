//! The four kinds. Each is idempotent by the step's key: `check` and `wait` change nothing;
//! `notify` publishes its `notify.requested` through the run's outbox, in the step's transaction,
//! so a step re-run after a crash that did not commit tells once; `http_request` sends the key as
//! `Idempotency-Key`, so the called service can tell a re-sent request from a new one.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::AccountId;
use ever_one_flow_api::doc::DurationText;
use ever_one_flow_api::step::{Output, ValueKind};
use ever_one_flow_api::{
    FlowSteps, Lookup, Polled, Runner, Started, StepEnv, StepFault, StepInput, StepKindSpec,
    StepRun,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::net::{Miss, Net, Probe};

/// The plugin id kinds name as their owner.
const OWNER: &str = "flow-steps-core";
/// How often `check` (with `for`) and `wait` (until a check passes) look again.
const EVERY: Duration = Duration::from_secs(10);

fn fault(miss: &Miss) -> StepFault {
    match miss {
        Miss::Failed(why) => StepFault::Transient(why.clone()),
        // Refused, or sent and maybe acted on: never sent again with another key.
        Miss::Refused(why) | Miss::Unknown(why) => StepFault::Permanent(why.clone()),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(with: &Value) -> Result<T, StepFault> {
    serde_json::from_value(with.clone()).map_err(|e| StepFault::Permanent(e.to_string()))
}

fn ts(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn at(handle: &Value, field: &str) -> Result<OffsetDateTime, StepFault> {
    handle
        .get(field)
        .and_then(Value::as_str)
        .and_then(|t| OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok())
        .ok_or_else(|| StepFault::Permanent(format!("the handle has no `{field}`")))
}

fn duration(text: Option<&str>) -> Result<Option<Duration>, StepFault> {
    text.map(|t| {
        DurationText::parse(t)
            .map(DurationText::duration)
            .ok_or_else(|| StepFault::Permanent(format!("`{t}` is not a duration")))
    })
    .transpose()
}

/// `now` plus `span`, refused when that is past the last date there is: a duration an input
/// fills in never overflows a date.
fn until(now: OffsetDateTime, span: Duration) -> Result<OffsetDateTime, StepFault> {
    time::Duration::try_from(span)
        .ok()
        .and_then(|span| now.checked_add(span))
        .ok_or_else(|| {
            StepFault::Permanent(format!(
                "{} seconds from now is past the last date there is",
                span.as_secs()
            ))
        })
}

fn probe_schema() -> Value {
    json!({
        "http": {
            "type": "object",
            "properties": {
                "url": { "type": "string", "minLength": 1, "maxLength": 2048 },
                "expect": { "type": "string", "pattern": "^([2-5]xx|[1-5][0-9][0-9])$" }
            },
            "required": ["url"], "additionalProperties": false
        },
        "tcp": {
            "type": "object",
            "properties": {
                "host": { "type": "string", "minLength": 1, "maxLength": 253 },
                "port": { "type": "integer", "minimum": 1, "maximum": 65535 }
            },
            "required": ["host", "port"], "additionalProperties": false
        },
        "certificate": {
            "type": "object",
            "properties": {
                "host": { "type": "string", "minLength": 1, "maxLength": 253 },
                "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                "days": { "type": "integer", "minimum": 0, "maximum": 3650 }
            },
            "required": ["host"], "additionalProperties": false
        }
    })
}

const DURATION: &str = "^[0-9]{1,6}[smhd]$";

fn check_inputs() -> Value {
    let mut properties = probe_schema();
    properties["for"] = json!({ "type": "string", "pattern": DURATION, "description": "Keep looking every 10 s for this long; every look must pass." });
    json!({ "type": "object", "properties": properties, "additionalProperties": false,
            "minProperties": 1 })
}

fn wait_inputs() -> Value {
    json!({
        "type": "object",
        "properties": {
            "for": { "type": "string", "pattern": DURATION, "description": "Wait this long." },
            "until": { "type": "object", "properties": probe_schema(), "additionalProperties": false,
                       "description": "Wait until this check passes (looking every 10 s)." }
        },
        "additionalProperties": false
    })
}

fn notify_inputs() -> Value {
    json!({
        "type": "object",
        "properties": {
            "to": {
                "description": "`saver` (default), or { \"accounts\": [ids] }, or { \"role\": \"admin\" }.",
                "oneOf": [
                    { "type": "string", "enum": ["saver"] },
                    { "type": "object", "properties": { "accounts": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 100 } },
                      "required": ["accounts"], "additionalProperties": false },
                    { "type": "object", "properties": { "role": { "type": "string", "minLength": 1, "maxLength": 64 } },
                      "required": ["role"], "additionalProperties": false }
                ]
            },
            "title": { "type": "string", "minLength": 1, "maxLength": 200 },
            "body": { "type": "string", "maxLength": 1000 },
            "href": { "type": "string", "maxLength": 512 }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

fn http_request_inputs() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": { "type": "string", "minLength": 1, "maxLength": 2048 },
            "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD"] },
            "headers": { "type": "object", "additionalProperties": { "type": "string", "maxLength": 4096 }, "maxProperties": 32 },
            "body": { "description": "Text, or an object sent as JSON." },
            "expect": { "type": "string", "pattern": "^([2-5]xx|[1-5][0-9][0-9])$" }
        },
        "required": ["url"],
        "additionalProperties": false
    })
}

const STATUS: Output = Output {
    name: "status",
    kind: ValueKind::Number,
    description: "The HTTP status it answered.",
};
const DAYS_LEFT: Output = Output {
    name: "days_left",
    kind: ValueKind::Number,
    description: "Whole days until the certificate ends.",
};
const TOLD: Output = Output {
    name: "told",
    kind: ValueKind::Number,
    description: "How many people the notification reached.",
};

/// `check`: an HTTP, TCP or certificate probe, once or for a while.
pub const CHECK: StepKindSpec = StepKindSpec {
    sentence: "Check that it answers",
    inputs: check_inputs,
    outputs: &[STATUS, DAYS_LEFT],
    cancellable: true,
    lasts: &["/for"],
    ..StepKindSpec::new("check", OWNER, "Check")
};

/// `wait`: a duration, or until a check passes.
pub const WAIT: StepKindSpec = StepKindSpec {
    sentence: "Wait {with.for}",
    inputs: wait_inputs,
    cancellable: true,
    max_timeout: Duration::from_hours(24 * 7),
    lasts: &["/for"],
    ..StepKindSpec::new("wait", OWNER, "Wait")
};

/// `notify`: the inbox (until notification channels register their own `notify`).
pub const NOTIFY: StepKindSpec = StepKindSpec {
    sentence: "Tell {with.to}: {with.title}",
    inputs: notify_inputs,
    outputs: &[TOLD],
    permission: "teams:read",
    fallback: true,
    timeout: Duration::from_mins(1),
    // Only shown: whom it tells (`to`) and where it links (`href`)
    // stay out of a trigger's reach in a child run.
    data: &["/title", "/body"],
    ..StepKindSpec::new("notify", OWNER, "Notify")
};

/// `http_request`: a call to one of the document's declared hosts, public addresses only.
pub const HTTP_REQUEST: StepKindSpec = StepKindSpec {
    sentence: "Call {with.url}",
    inputs: http_request_inputs,
    outputs: &[STATUS],
    hosts: &["/url"],
    timeout: Duration::from_mins(1),
    max_timeout: Duration::from_mins(10),
    ..StepKindSpec::new("http_request", OWNER, "HTTP request")
};

/// Registers the four kinds into `steps`, calling out under `net`'s rules.
pub fn register(steps: &FlowSteps, net: Net) {
    let _ = steps.register(CHECK, Runner::Code(Arc::new(Check(net))));
    let _ = steps.register(WAIT, Runner::Code(Arc::new(Wait(net))));
    let _ = steps.register(NOTIFY, Runner::Code(Arc::new(Notify)));
    let _ = steps.register(HTTP_REQUEST, Runner::Code(Arc::new(HttpRequest(net))));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckWith {
    #[serde(flatten)]
    probe: Probe,
    #[serde(default, rename = "for")]
    for_: Option<String>,
}

/// `check`'s code.
pub struct Check(pub Net);

#[async_trait]
impl StepRun for Check {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let with: CheckWith = parse(&input.with)?;
        let span = duration(with.for_.as_deref())?;
        let now = cx.now();
        // Refused before it looks: a span past any date never runs.
        let ends = span.map(|span| until(now, span)).transpose()?;
        let outputs = self.0.probe(&with.probe, now).await.map_err(|m| {
            cx.log(&format!("the check failed: {}", m.reason()));
            fault(&m)
        })?;
        cx.log("the check passed");
        match span.zip(ends) {
            None => Ok(Started::Done(outputs)),
            Some((span, ends)) => Ok(Started::Running {
                handle: json!({
                    "key": input.key,
                    "with": input.with,
                    "until": ts(ends),
                    "outputs": outputs,
                }),
                poll_after: EVERY.min(span),
            }),
        }
    }

    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let with: CheckWith = parse(handle.get("with").unwrap_or(&Value::Null))?;
        let until = at(handle, "until")?;
        let now = cx.now();
        match self.0.probe(&with.probe, now).await {
            Err(miss) => {
                cx.log(&format!("the check failed: {}", miss.reason()));
                Ok(Polled::Failed {
                    reason: miss.reason().to_owned(),
                    retryable: matches!(miss, Miss::Failed(_)),
                })
            }
            Ok(outputs) if now >= until => Ok(Polled::Done(outputs)),
            Ok(_) => Ok(Polled::Running { poll_after: EVERY }),
        }
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        // Looking is all it does: stopping is not looking again.
        Ok(())
    }

    async fn lookup(&self, _cx: &dyn StepEnv, _input: &StepInput) -> Result<Lookup, StepFault> {
        // It only looks: nothing runs once its step stopped.
        Ok(Lookup::None)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitWith {
    #[serde(default, rename = "for")]
    for_: Option<String>,
    #[serde(default)]
    until: Option<Probe>,
}

/// `wait`'s code.
pub struct Wait(pub Net);

#[async_trait]
impl StepRun for Wait {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let with: WaitWith = parse(&input.with)?;
        let now = cx.now();
        match (duration(with.for_.as_deref())?, with.until) {
            (Some(span), None) => Ok(Started::Running {
                handle: json!({ "key": input.key, "until": ts(until(now, span)?) }),
                poll_after: span,
            }),
            (None, Some(probe)) => match self.0.probe(&probe, now).await {
                Ok(_) => Ok(Started::Done(Map::new())),
                Err(Miss::Refused(why)) => Err(StepFault::Permanent(why)),
                // A probe only looks (`GET`, `HEAD`, a connection): it is never in doubt.
                Err(Miss::Failed(_) | Miss::Unknown(_)) => Ok(Started::Running {
                    handle: json!({ "key": input.key, "probe": input.with["until"] }),
                    poll_after: EVERY,
                }),
            },
            _ => Err(StepFault::Permanent(
                "name exactly one of `for` and `until`".into(),
            )),
        }
    }

    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault> {
        let now = cx.now();
        if let Some(probe) = handle.get("probe") {
            let probe: Probe = parse(probe)?;
            return Ok(match self.0.probe(&probe, now).await {
                Ok(_) => Polled::Done(Map::new()),
                Err(Miss::Refused(why)) => Polled::Failed {
                    reason: why,
                    retryable: false,
                },
                Err(Miss::Failed(_) | Miss::Unknown(_)) => Polled::Running { poll_after: EVERY },
            });
        }
        let until = at(handle, "until")?;
        if now >= until {
            Ok(Polled::Done(Map::new()))
        } else {
            let left = (until - now).try_into().unwrap_or(EVERY);
            Ok(Polled::Running { poll_after: left })
        }
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }

    async fn lookup(&self, _cx: &dyn StepEnv, _input: &StepInput) -> Result<Lookup, StepFault> {
        // Waiting is all it does: nothing runs once its step stopped.
        Ok(Lookup::None)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum To {
    Word(String),
    Accounts { accounts: Vec<String> },
    Role { role: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotifyWith {
    #[serde(default)]
    to: Option<To>,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    href: Option<String>,
}

/// `notify`'s code: a `notify.requested` for the inbox, on the run's topic.
pub struct Notify;

impl Notify {
    /// The accounts `to` names that are members of the run's workspace.
    async fn accounts(cx: &dyn StepEnv, to: Option<To>) -> Result<Vec<AccountId>, StepFault> {
        let word = |w: &str| w == "saver";
        match to {
            None => cx
                .saver()
                .map(|s| vec![s])
                .ok_or_else(|| StepFault::Permanent("the run has no saver to tell".into())),
            Some(To::Word(w)) if word(&w) => cx
                .saver()
                .map(|s| vec![s])
                .ok_or_else(|| StepFault::Permanent("the run has no saver to tell".into())),
            Some(To::Word(w)) => Err(StepFault::Permanent(format!(
                "`to` is `saver`, accounts or a role, not `{w}`"
            ))),
            Some(To::Accounts { accounts }) => {
                let members = Self::members(cx).await?;
                Ok(members
                    .into_iter()
                    .filter(|(id, _)| accounts.iter().any(|a| a == &id.to_string()))
                    .map(|(id, _)| id)
                    .collect())
            }
            Some(To::Role { role }) => {
                let members = Self::members(cx).await?;
                Ok(members
                    .into_iter()
                    .filter(|(_, r)| *r == role)
                    .map(|(id, _)| id)
                    .collect())
            }
        }
    }

    async fn members(cx: &dyn StepEnv) -> Result<Vec<(AccountId, String)>, StepFault> {
        let answer = cx
            .invoke("teams.members", json!({}))
            .await
            .map_err(|e| StepFault::from_error(&e))?;
        Ok(answer
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|m| {
                        let id = m.get("account_id")?.as_str()?.parse().ok()?;
                        let role = m.get("role")?.as_str()?.to_owned();
                        Some((id, role))
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[async_trait]
impl StepRun for Notify {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let with: NotifyWith = parse(&input.with)?;
        let mut accounts = Self::accounts(cx, with.to).await?;
        accounts.sort_by_key(ToString::to_string);
        accounts.dedup();
        if accounts.is_empty() {
            return Err(StepFault::Permanent(
                "nobody in the workspace matches `to`".into(),
            ));
        }
        cx.emit(
            "notify.requested",
            json!({
                "account_ids": accounts.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "title": with.title,
                "body": with.body,
                "href": with.href,
                "kind": "workflow",
                "workspace_id": cx.workspace().to_string(),
                "request_key": input.key,
            }),
        );
        cx.log(&format!("told {} people", accounts.len()));
        let mut out = Map::new();
        out.insert("told".into(), accounts.len().into());
        Ok(Started::Done(out))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }

    async fn lookup(&self, _cx: &dyn StepEnv, _input: &StepInput) -> Result<Lookup, StepFault> {
        // Its work is the event its step commits: a start whose transaction was lost told
        // nobody, and is never recorded as told.
        Ok(Lookup::None)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestWith {
    url: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    headers: Map<String, Value>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    expect: Option<String>,
}

/// Headers the call sets itself.
const OWN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "idempotency-key",
];

/// `http_request`'s code.
pub struct HttpRequest(pub Net);

#[async_trait]
impl StepRun for HttpRequest {
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault> {
        let with: RequestWith = parse(&input.with)?;
        let method = with.method.as_deref().unwrap_or("GET");
        let mut headers = Vec::new();
        for (name, value) in &with.headers {
            if OWN_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                return Err(StepFault::Permanent(format!(
                    "the call sets `{name}` itself"
                )));
            }
            let Some(value) = value.as_str() else {
                return Err(StepFault::Permanent(format!("header `{name}` is not text")));
            };
            headers.push((name.clone(), value.to_owned()));
        }
        let body = match with.body {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.into_bytes()),
            Some(other) => {
                headers.push(("content-type".into(), "application/json".into()));
                Some(other.to_string().into_bytes())
            }
        };
        let (status, excerpt) = self
            .0
            .call(method, &with.url, &headers, body, &input.key)
            .await
            .map_err(|m| {
                cx.log(&format!("{method} {} failed: {}", with.url, m.reason()));
                fault(&m)
            })?;
        cx.log(&format!("{method} {} answered {status}", with.url));
        if !excerpt.is_empty() {
            // Cut once filtered: a secret value across the cut is hidden whole first.
            let line = format!("answer: {excerpt}");
            cx.log_cut(&line, "answer: ".len() + crate::net::EXCERPT);
        }
        if !crate::net::expected(with.expect.as_deref(), status) {
            let reason = format!(
                "it answered {status}, not {}",
                with.expect.as_deref().unwrap_or("2xx")
            );
            return Err(if status >= 500 || status == 429 {
                StepFault::Transient(reason)
            } else {
                StepFault::Permanent(reason)
            });
        }
        let mut out = Map::new();
        out.insert("status".into(), status.into());
        Ok(Started::Done(out))
    }

    async fn poll(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<Polled, StepFault> {
        Ok(Polled::Done(Map::new()))
    }

    async fn cancel(&self, _cx: &dyn StepEnv, _handle: &Value) -> Result<(), StepFault> {
        Ok(())
    }

    async fn lookup(&self, _cx: &dyn StepEnv, _input: &StepInput) -> Result<Lookup, StepFault> {
        // A request may have been sent: only the called service knows, and it is never sent
        // again from a cancel.
        Ok(Lookup::Unknown)
    }
}
