//! The notifications actions of a team's channels and rules (spec 038 / H17 §3.7 item 28): what the
//! console, `/v1/actions` (so `ever-one notifications` and `ever-one call`), MCP and the assistant
//! can do, through the same functions as the routes under `/v1/notifications/channels` and `/rules`
//! ([`crate::manage`]).

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Map, Value, json};

use crate::manage::{MANAGE, Manage, input};

/// One of the ten operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    ChannelsList,
    ChannelsCreate,
    ChannelsUpdate,
    ChannelsDelete,
    ChannelsEnable,
    ChannelsTest,
    RulesList,
    RulesCreate,
    RulesUpdate,
    RulesDelete,
}

const ALL: [Op; 10] = [
    Op::ChannelsList,
    Op::ChannelsCreate,
    Op::ChannelsUpdate,
    Op::ChannelsDelete,
    Op::ChannelsEnable,
    Op::ChannelsTest,
    Op::RulesList,
    Op::RulesCreate,
    Op::RulesUpdate,
    Op::RulesDelete,
];

/// A notifications action.
struct NotificationsAction(Manage, Op);

/// Every notifications action.
pub(crate) fn all(manage: &Manage) -> Vec<Arc<dyn Action>> {
    ALL.into_iter()
        .map(|op| Arc::new(NotificationsAction(manage.clone(), op)) as Arc<dyn Action>)
        .collect()
}

fn schema(properties: &Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// The input without `id`, for a patch.
fn without_id(input: &Value) -> Value {
    let mut map: Map<String, Value> = input.as_object().cloned().unwrap_or_default();
    map.remove("id");
    Value::Object(map)
}

#[async_trait]
impl Action for NotificationsAction {
    fn name(&self) -> &'static str {
        match self.1 {
            Op::ChannelsList => "notifications.channels.list",
            Op::ChannelsCreate => "notifications.channels.create",
            Op::ChannelsUpdate => "notifications.channels.update",
            Op::ChannelsDelete => "notifications.channels.delete",
            Op::ChannelsEnable => "notifications.channels.enable",
            Op::ChannelsTest => "notifications.channels.test",
            Op::RulesList => "notifications.rules.list",
            Op::RulesCreate => "notifications.rules.create",
            Op::RulesUpdate => "notifications.rules.update",
            Op::RulesDelete => "notifications.rules.delete",
        }
    }

    fn description(&self) -> &'static str {
        match self.1 {
            Op::ChannelsList => {
                "List the team's notification channels (Slack, email, webhooks, …), secrets masked, with their state and fixed addresses."
            }
            Op::ChannelsCreate => {
                "Add a team notification channel of a kind (`slack`, `email`, `webhook`, …) with its settings and secrets; fixed email addresses are sent a confirmation link."
            }
            Op::ChannelsUpdate => {
                "Change a team notification channel: its name, settings, secrets, quiet hours, digest or fixed addresses; a secret left out stays as it was."
            }
            Op::ChannelsDelete => {
                "Delete a team notification channel and take it out of every rule."
            }
            Op::ChannelsEnable => {
                "Turn a team notification channel on (active again, whatever failed before) or off."
            }
            Op::ChannelsTest => {
                "Send a sample notice through a team notification channel now and show what its service answered and how long it took."
            }
            Op::RulesList => "List the team's notification rules.",
            Op::RulesCreate => {
                "Add a team notification rule: which notices (categories, events, least severity) where (projects, environments, resources, labels) go to which channels, now or in a digest."
            }
            Op::RulesUpdate => {
                "Change a team notification rule, a default one too; what is given replaces what was."
            }
            Op::RulesDelete => {
                "Delete a team notification rule; a default rule deleted is not made again."
            }
        }
    }

    fn input_schema(&self) -> Value {
        let id = json!({ "type": "string", "description": "The channel's id (`nch_…`)." });
        let rule_id = json!({ "type": "string", "description": "The rule's id (`nrl_…`)." });
        let config = json!({
            "type": "object",
            "description": "The kind's settings; its URL or key goes in `secrets`. `email` and `in_app`: `recipients` {roles, permission, actor, members_with_access}; `email` may add `via` {transport: smtp|resend, from} to send through the team's own server."
        });
        let secrets = json!({
            "type": "object",
            "writeOnly": true,
            "description": "The kind's secret fields (a webhook's `url`, a bot's `token`; an email channel's own server's `url` or `api_key`), sealed and only ever shown masked. One left out of a change stays as it was."
        });
        let quiet = json!({
            "description": "Quiet hours {start, end, days, critical_bypass, timezone}, or null for none."
        });
        let digest = json!({
            "description": "Digest time {cadence: hourly|daily, at, timezone}, or null for hourly."
        });
        let addresses = json!({
            "type": "array", "items": { "type": "string" },
            "description": "An email channel's fixed addresses; each new one is sent a confirmation link and hears nothing until it confirms."
        });
        let scope = json!({
            "type": "object",
            "description": "Where: {projects, environments (id, name or kind), resources, labels}; empty matches everywhere."
        });
        let matching = json!({
            "type": "object",
            "description": "Which: {categories, events (`deployment.*`), min_severity}; empty matches every notice."
        });
        let channels = json!({ "type": "array", "items": { "type": "string" }, "minItems": 1 });
        let delivery = json!({ "type": "string", "enum": ["immediate", "digest", "both"] });
        let repeat = json!({
            "type": ["integer", "null"], "minimum": 60, "maximum": 604_800,
            "description": "Send an open condition again every this many seconds."
        });
        match self.1 {
            Op::ChannelsList | Op::RulesList => schema(&json!({}), &[]),
            Op::ChannelsCreate => schema(
                &json!({
                    "kind": { "type": "string" }, "name": { "type": "string" },
                    "config": config, "secrets": secrets, "quiet_hours": quiet,
                    "digest": digest, "addresses": addresses,
                }),
                &["kind", "name"],
            ),
            Op::ChannelsUpdate => schema(
                &json!({
                    "id": id, "name": { "type": "string" }, "config": config,
                    "secrets": secrets, "quiet_hours": quiet, "digest": digest,
                    "addresses": addresses,
                }),
                &["id"],
            ),
            Op::ChannelsDelete => schema(&json!({ "id": id }), &["id"]),
            Op::ChannelsEnable => schema(
                &json!({ "id": id, "enabled": { "type": "boolean" } }),
                &["id", "enabled"],
            ),
            Op::ChannelsTest => schema(
                &json!({
                    "id": id,
                    "event_type": { "type": "string", "description": "A sample of this event (default: a failed deployment)." },
                }),
                &["id"],
            ),
            Op::RulesCreate => schema(
                &json!({
                    "name": { "type": "string" }, "scope": scope, "match": matching,
                    "channel_ids": channels, "delivery": delivery,
                    "repeat_interval_s": repeat, "enabled": { "type": "boolean" },
                }),
                &["name", "channel_ids"],
            ),
            Op::RulesUpdate => schema(
                &json!({
                    "id": rule_id, "name": { "type": "string" }, "scope": scope,
                    "match": matching, "channel_ids": channels, "delivery": delivery,
                    "repeat_interval_s": repeat, "enabled": { "type": "boolean" },
                }),
                &["id"],
            ),
            Op::RulesDelete => schema(&json!({ "id": rule_id }), &["id"]),
        }
    }

    fn permission(&self) -> &'static str {
        MANAGE
    }

    fn destructive(&self) -> bool {
        matches!(self.1, Op::ChannelsDelete | Op::RulesDelete)
    }

    /// Reading a team's channels is checked with `notifications:manage` (they hold its
    /// credentials, masked) but changes nothing.
    fn read_only(&self) -> bool {
        matches!(self.1, Op::ChannelsList | Op::RulesList)
    }

    async fn run(&self, cx: &ActionContext, input_value: Value) -> Result<Value, OneError> {
        let m = &self.0;
        let (p, ws) = (&cx.principal, cx.workspace);
        match self.1 {
            Op::ChannelsList => m.channels(ws).await.map(Value::Array),
            Op::ChannelsCreate => m.create_channel(p, ws, input(input_value)?).await,
            Op::ChannelsUpdate => {
                let id = required_str(&input_value, "id")?.to_owned();
                m.update_channel(p, ws, &id, input(without_id(&input_value))?)
                    .await
            }
            Op::ChannelsDelete => {
                let id = required_str(&input_value, "id")?;
                m.delete_channel(p, ws, id).await?;
                Ok(json!({ "deleted": id }))
            }
            Op::ChannelsEnable => {
                let id = required_str(&input_value, "id")?;
                let enabled = input_value
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| OneError::invalid("`enabled` is true or false"))?;
                m.enable_channel(p, ws, id, enabled).await
            }
            Op::ChannelsTest => {
                let id = required_str(&input_value, "id")?;
                let event = input_value.get("event_type").and_then(Value::as_str);
                m.test_channel(p, ws, id, event).await
            }
            Op::RulesList => m.rules(ws).await.map(Value::Array),
            Op::RulesCreate => m.create_rule(p, ws, input(input_value)?).await,
            Op::RulesUpdate => {
                let id = required_str(&input_value, "id")?.to_owned();
                m.update_rule(p, ws, &id, input(without_id(&input_value))?)
                    .await
            }
            Op::RulesDelete => {
                let id = required_str(&input_value, "id")?;
                m.delete_rule(p, ws, id).await?;
                Ok(json!({ "deleted": id }))
            }
        }
    }
}
