//! The notifications actions of a person's own preferences, devices and digest, the event
//! catalogue, and a team's delivery log (spec 038 / H17 §3.7 item 28): what the
//! console, `/v1/actions` (so `ever-one notifications` and `ever-one call`), MCP and the assistant
//! can do, through the same functions as their routes.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError};
use ever_one_http_api::ApiError;
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};

use crate::manage::{MANAGE, Manage, input};
use crate::personal::{Personal, READ};
use crate::webpush;

/// One of the ten operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    PreferencesGet,
    PreferencesUpdate,
    DevicesList,
    DevicesSubscribe,
    DevicesUnsubscribe,
    DeliveriesList,
    DeliveriesReplay,
    CatalogueList,
    DigestPreview,
    RulesPreview,
}

const ALL: [Op; 10] = [
    Op::PreferencesGet,
    Op::PreferencesUpdate,
    Op::DevicesList,
    Op::DevicesSubscribe,
    Op::DevicesUnsubscribe,
    Op::DeliveriesList,
    Op::DeliveriesReplay,
    Op::CatalogueList,
    Op::DigestPreview,
    Op::RulesPreview,
];

/// What these actions need.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) manage: Manage,
    pub(crate) personal: Personal,
    pub(crate) devices: webpush::Http,
}

/// A notifications action of this file.
struct PersonalAction(Deps, Op);

/// Every action of this file.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    ALL.into_iter()
        .map(|op| Arc::new(PersonalAction(deps.clone(), op)) as Arc<dyn Action>)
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

/// A route's refusal as an action's.
fn one(e: ApiError) -> OneError {
    match e.status {
        400 | 422 => OneError::invalid(e.detail),
        403 => OneError::forbidden(e.detail),
        404 => OneError::not_found(e.detail),
        409 => OneError::Conflict(e.detail),
        503 => OneError::NotConfigured(e.detail),
        _ => OneError::Upstream {
            service: "notifications".into(),
            message: e.detail,
        },
    }
}

fn me(cx: &ActionContext) -> Result<AccountId, OneError> {
    cx.principal
        .account()
        .ok_or_else(|| OneError::forbidden("a person's own settings: sign in"))
}

#[async_trait]
impl Action for PersonalAction {
    fn name(&self) -> &'static str {
        match self.1 {
            Op::PreferencesGet => "notifications.preferences.get",
            Op::PreferencesUpdate => "notifications.preferences.update",
            Op::DevicesList => "notifications.webpush.list",
            Op::DevicesSubscribe => "notifications.webpush.subscribe",
            Op::DevicesUnsubscribe => "notifications.webpush.unsubscribe",
            Op::DeliveriesList => "notifications.deliveries.list",
            Op::DeliveriesReplay => "notifications.deliveries.replay",
            Op::CatalogueList => "notifications.catalogue.list",
            Op::DigestPreview => "notifications.digest.preview",
            Op::RulesPreview => "notifications.rules.preview",
        }
    }

    fn description(&self) -> &'static str {
        match self.1 {
            Op::PreferencesGet => {
                "Show your notification preferences: per event or category, muted projects, quiet hours, digest time and time zone."
            }
            Op::PreferencesUpdate => {
                "Change your notification preferences; what is given replaces what was (an event's or category's setting is `mute`, `in_app`, `in_app+email` or `+push`)."
            }
            Op::DevicesList => {
                "List your browsers that receive push notifications, and the key a browser subscribes with."
            }
            Op::DevicesSubscribe => {
                "Subscribe a browser to your push notifications with its PushSubscription, a label and the least severity it receives (at most 20 browsers)."
            }
            Op::DevicesUnsubscribe => "Remove one of your browsers from push notifications.",
            Op::DeliveriesList => {
                "List the team's notification deliveries, newest first: each notice, channel, state, attempts and the service's last answer."
            }
            Op::DeliveriesReplay => {
                "Send a team's sent, failed or suppressed notification delivery again from its first attempt."
            }
            Op::CatalogueList => {
                "List the notification events: type, category, default severity, whether on by default, and what resolves each."
            }
            Op::DigestPreview => {
                "Show what your next notification digests hold now, as the email would show it."
            }
            Op::RulesPreview => {
                "Show whom a rule's channels reach: each people channel's members by its recipients and its confirmed fixed addresses, before each notice's subject and each person's own settings."
            }
        }
    }

    fn input_schema(&self) -> Value {
        let id = |what: &str| json!({ "type": "string", "description": what });
        match self.1 {
            Op::PreferencesGet | Op::DevicesList | Op::CatalogueList | Op::DigestPreview => {
                schema(&json!({}), &[])
            }
            Op::PreferencesUpdate => schema(
                &json!({
                    "per_event": { "type": "object", "description": "Event type or category → `mute`, `in_app`, `in_app+email` or `+push`; the whole map." },
                    "muted_projects": { "type": "array", "items": { "type": "string" } },
                    "quiet_hours": { "description": "{start, end, days, critical_bypass, timezone}, or null for none." },
                    "digest": { "description": "{cadence: hourly|daily, at, timezone}, or null for daily at 08:00." },
                    "timezone": { "type": "string", "description": "An IANA time zone (`Europe/Berlin`)." },
                }),
                &[],
            ),
            Op::DevicesSubscribe => schema(
                &json!({
                    "endpoint": { "type": "string", "description": "The push service's URL for this browser." },
                    "expirationTime": {},
                    "keys": {
                        "type": "object",
                        "writeOnly": true,
                        "description": "The browser's `p256dh` and `auth` keys, from its PushSubscription.",
                    },
                    "label": { "type": "string" },
                    "min_severity": { "type": "string", "enum": ["info", "warning", "critical"] },
                }),
                &["endpoint", "keys"],
            ),
            Op::DevicesUnsubscribe => {
                schema(&json!({ "id": id("The device's id (`nch_…`).") }), &["id"])
            }
            Op::DeliveriesList => schema(
                &json!({
                    "channel": id("One channel's deliveries (`nch_…`)."),
                    "status": { "type": "string", "enum": ["pending", "sent", "failed", "suppressed", "grouped", "held"] },
                    "before": id("Older than this delivery (`dlv_…`), for the next page."),
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                }),
                &[],
            ),
            Op::DeliveriesReplay => schema(
                &json!({ "id": id("The delivery's id (`dlv_…`).") }),
                &["id"],
            ),
            Op::RulesPreview => schema(
                &json!({ "channel_ids": { "type": "array", "items": { "type": "string" }, "minItems": 1 } }),
                &["channel_ids"],
            ),
        }
    }

    fn permission(&self) -> &'static str {
        match self.1 {
            Op::DeliveriesList | Op::DeliveriesReplay | Op::RulesPreview => MANAGE,
            _ => READ,
        }
    }

    fn destructive(&self) -> bool {
        self.1 == Op::DevicesUnsubscribe
    }

    /// A person's own changes are checked with `notifications:read` (every member may make
    /// them, to their own account only) but they are changes; the delivery log is checked with
    /// `notifications:manage` and only reads.
    fn read_only(&self) -> bool {
        matches!(
            self.1,
            Op::PreferencesGet
                | Op::DevicesList
                | Op::DeliveriesList
                | Op::CatalogueList
                | Op::DigestPreview
                | Op::RulesPreview
        )
    }

    async fn run(&self, cx: &ActionContext, value: Value) -> Result<Value, OneError> {
        let d = &self.0;
        match self.1 {
            Op::PreferencesGet => d.personal.preferences(me(cx)?).await,
            Op::PreferencesUpdate => d.personal.update_preferences(me(cx)?, input(value)?).await,
            Op::DevicesList => webpush::list_for(&d.devices, &me(cx)?.to_string())
                .await
                .map_err(one),
            Op::DevicesSubscribe => {
                let (_, device) =
                    webpush::subscribe_for(&d.devices, &me(cx)?.to_string(), input(value)?)
                        .await
                        .map_err(one)?;
                Ok(device)
            }
            Op::DevicesUnsubscribe => {
                let id = required_str(&value, "id")?;
                webpush::unsubscribe_for(&d.devices, &me(cx)?.to_string(), id)
                    .await
                    .map_err(one)?;
                Ok(json!({ "removed": id }))
            }
            Op::DeliveriesList => d
                .manage
                .deliveries(cx.workspace, input(value)?)
                .await
                .map(Value::Array),
            Op::DeliveriesReplay => {
                let id = required_str(&value, "id")?;
                d.manage
                    .replay_delivery(&cx.principal, cx.workspace, id)
                    .await
            }
            Op::CatalogueList => Ok(Value::Array(d.personal.catalogue())),
            Op::DigestPreview => d.personal.digest_preview(me(cx)?).await,
            Op::RulesPreview => {
                let ids: Vec<String> = value
                    .get("channel_ids")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| OneError::invalid(format!("`channel_ids`: {e}")))?
                    .unwrap_or_default();
                d.manage.preview(cx.workspace, &ids).await.map(Value::Array)
            }
        }
    }
}
