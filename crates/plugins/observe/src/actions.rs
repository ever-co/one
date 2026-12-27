//! Observability actions (spec 037 / H16): the assistant's tools, `/v1/actions`, MCP and the
//! CLI (`ever-one call`). Each one runs the same function as its REST route.
//!
//! - Reading needs `observe:read` anywhere in the workspace (`Scoping::Filtered`), as the routes
//!   do; acknowledging an alert and running a check now need `observe:write`.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext, Scoping};
use serde_json::{Value, json};

use crate::Deps;

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $scoping:ident, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Deps);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn scoping(&self) -> Scoping {
                Scoping::$scoping
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = &self.0;
                $body
            }
        }
    };
}

/// An input read as `T`, its fields checked by `T`'s own rules.
fn read<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, OneError> {
    serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))
}

fn props(fields: &[(&str, &str)]) -> Value {
    let mut map = serde_json::Map::new();
    for (name, description) in fields {
        map.insert(
            (*name).to_owned(),
            json!({ "type": "string", "description": description }),
        );
    }
    Value::Object(map)
}

action!(
    EventsList,
    "observe.events.list",
    "List the team's events timeline (deploys, alerts, uptime, jobs, variables changed and more), newest first, filtered by resource, project, environment, node, kind (a type or a prefix such as `deployment.`), severity and time.",
    "observe:read",
    Filtered,
    {
        let mut p = props(&[
            ("resource", "A resource id."),
            ("project", "A project id."),
            ("environment", "An environment id."),
            ("node", "A node (server) id."),
            ("kind", "An event type, or a prefix ending in `.`."),
            ("severity", "info, success, warning or critical."),
            ("since", "From, an RFC 3339 time."),
            ("until", "Until, an RFC 3339 time."),
            ("before", "The `next` of the page before."),
        ]);
        p["limit"] = json!({ "type": "integer", "minimum": 1, "maximum": 200 });
        json!({ "type": "object", "properties": p, "additionalProperties": false })
    },
    |deps, cx, input| crate::events::api::page(deps, cx.workspace, read(input)?).await
);

action!(
    AlertsList,
    "observe.alerts.list",
    "List the team's alerts that are pending, firing or flapping, and those resolved in the last day.",
    "observe:read",
    Filtered,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| crate::alerts::api::alerts_in(deps, cx.workspace).await
);

action!(
    AlertRules,
    "observe.alerts.rules",
    "List the team's alert rules (metric, log, absence and uptime), the default ones included.",
    "observe:read",
    Filtered,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| crate::alerts::api::rules_in(deps, cx.workspace).await
);

action!(
    AlertAck,
    "observe.alerts.ack",
    "Acknowledge a firing alert: its notices stop repeating until it resolves.",
    "observe:write",
    Workspace,
    json!({
        "type": "object",
        "properties": props(&[
            ("rule", "The alert's rule id."),
            ("hash", "The alert's labels hash, as the alerts list shows it."),
        ]),
        "required": ["rule", "hash"],
        "additionalProperties": false,
    }),
    |deps, cx, input| {
        let rule = required_str(&input, "rule")?;
        let hash = required_str(&input, "hash")?;
        crate::alerts::api::ack_in(deps, cx.workspace, &cx.principal, rule, hash).await?;
        Ok(json!({ "acknowledged": true }))
    }
);

action!(
    UptimeList,
    "observe.uptime.list",
    "List the team's uptime checks with their state and their 24-hour, 30-day and 90-day uptime.",
    "observe:read",
    Filtered,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, cx, _input| crate::uptime::api::listing(deps, cx.workspace).await
);

action!(
    UptimeIncidents,
    "observe.uptime.incidents",
    "List an uptime check's last 100 incidents, newest first.",
    "observe:read",
    Filtered,
    json!({
        "type": "object",
        "properties": props(&[("check", "The check's id.")]),
        "required": ["check"],
        "additionalProperties": false,
    }),
    |deps, cx, input| crate::uptime::api::incidents_in(
        deps,
        cx.workspace,
        required_str(&input, "check")?
    )
    .await
);

action!(
    UptimeRun,
    "observe.uptime.run",
    "Run an uptime check now at its vantage points and show the round; nothing is recorded.",
    "observe:write",
    Workspace,
    json!({
        "type": "object",
        "properties": props(&[("check", "The check's id.")]),
        "required": ["check"],
        "additionalProperties": false,
    }),
    |deps, cx, input| crate::uptime::api::run_in(
        deps,
        cx.workspace,
        required_str(&input, "check")?
    )
    .await
);

action!(
    MetricsQuery,
    "observe.metrics.query",
    "Query a metric series of the team: an aggregate over a range (the last hour unless set), per group of labels.",
    "observe:read",
    Filtered,
    json!({
        "type": "object",
        "properties": {
            "series": { "type": "string", "description": "A series of the catalogue, such as proc_cpu_percent." },
            "agg": { "type": "string", "enum": ["avg", "sum", "min", "max", "last", "p95"] },
            "matchers": { "type": "array", "items": { "type": "object" } },
            "group_by": { "type": "array", "items": { "type": "string" } },
            "from": { "type": "string", "description": "From, an RFC 3339 time." },
            "to": { "type": "string", "description": "To, an RFC 3339 time." },
            "step": { "type": "integer", "minimum": 60 },
        },
        "required": ["series"],
        "additionalProperties": false,
    }),
    |deps, cx, input| {
        let result = crate::dashboards::query_in(deps, cx.workspace, read(input)?).await?;
        serde_json::to_value(result).map_err(OneError::internal)
    }
);

action!(
    TrafficTop,
    "observe.traffic.top",
    "List one host's most asked paths, most frequent referrer hosts or countries over a range.",
    "observe:read",
    Filtered,
    {
        let mut p = props(&[
            ("host", "The host."),
            ("kind", "path, referrer or country (path unless set)."),
            ("from", "From, an RFC 3339 time."),
            ("to", "To, an RFC 3339 time."),
        ]);
        p["limit"] = json!({ "type": "integer", "minimum": 1, "maximum": 50 });
        json!({ "type": "object", "properties": p, "required": ["host"], "additionalProperties": false })
    },
    |deps, cx, input| {
        let ask: crate::traffic::Ask = read(input)?;
        crate::traffic::top_value(deps, cx.workspace, &ask).await
    }
);

/// Every observability action.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    vec![
        Arc::new(EventsList(deps.clone())),
        Arc::new(AlertsList(deps.clone())),
        Arc::new(AlertRules(deps.clone())),
        Arc::new(AlertAck(deps.clone())),
        Arc::new(UptimeList(deps.clone())),
        Arc::new(UptimeIncidents(deps.clone())),
        Arc::new(UptimeRun(deps.clone())),
        Arc::new(MetricsQuery(deps.clone())),
        Arc::new(TrafficTop(deps.clone())),
    ]
}
