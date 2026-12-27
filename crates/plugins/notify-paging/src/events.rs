//! `paging`: a paging service's Events API v2 (decision 6, 26). The service tracks the condition
//! and pages whoever is on call, so a notice is an event on it: a notice that opens a condition,
//! or one that neither opens nor resolves, `trigger`s; a resolution `resolve`s; an
//! acknowledgement (`notify.acknowledged`) `acknowledge`s. All three carry the notice's
//! `dedupe_key` as the `dedup_key`, the key the condition's opening, resolution and
//! acknowledgement share, so the service ties them to one incident. The routing key is the
//! credential; the endpoint is the service's events URL (none is assumed). The channel tracks
//! conditions: the router sends it each notice alone, never grouped or in a digest, and tells it
//! of acknowledgements.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_notify_api::{
    ACKNOWLEDGED_EVENT, Notice, NoticeState, NotifyChannel, NotifyError, Payload, RateLimit,
    RenderCx, ResolvedConfig, Sent, Severity, render,
};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;

use crate::send::{self, Reach};

/// The Events API's limits on a summary, a dedup key and a link's text.
const SUMMARY_MAX: usize = 1024;
const DEDUP_KEY_MAX: usize = 255;
const LINK_TEXT_MAX: usize = 256;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Paging {
    pub(crate) reach: Reach,
}

/// What an event does to the service's incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Trigger,
    Acknowledge,
    Resolve,
}

impl Action {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Trigger => "trigger",
            Self::Acknowledge => "acknowledge",
            Self::Resolve => "resolve",
        }
    }
}

/// The action a notice is.
pub(crate) fn action(notice: &Notice) -> Action {
    if notice.event_type == ACKNOWLEDGED_EVENT {
        Action::Acknowledge
    } else if notice.state == NoticeState::Resolved {
        Action::Resolve
    } else {
        Action::Trigger
    }
}

/// A severity in the Events API's words (a success is information).
const fn severity(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "critical",
        Severity::Warning => "warning",
        Severity::Info | Severity::Success => "info",
    }
}

/// A routing (integration) key: 20 to 64 letters and digits (32 at most services).
fn valid_key(key: &str) -> bool {
    (20..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// A notice's trigger: the summary, where and what, and the notice's own text as details.
fn trigger(notice: &Notice, cx: &RenderCx) -> Value {
    let mut details = Map::new();
    details.insert("category".into(), notice.category.clone().into());
    details.insert("event".into(), notice.event_type.clone().into());
    if !notice.summary.is_empty() {
        details.insert("summary".into(), notice.summary.clone().into());
    }
    for field in &notice.fields {
        details.insert(field.label.clone(), field.value.clone().into());
    }
    let mut payload = json!({
        "summary": render::truncate(&notice.title, SUMMARY_MAX),
        "source": notice
            .resource
            .as_deref()
            .or(notice.project.as_deref())
            .unwrap_or(&cx.instance_name),
        "severity": severity(notice.severity),
        "timestamp": notice.occurred_at.format(&Rfc3339).unwrap_or_default(),
        "class": notice.event_type,
        "custom_details": details,
    });
    if let Some(project) = &notice.project {
        payload["group"] = project.clone().into();
    }
    if let Some(environment) = &notice.environment {
        payload["component"] = environment.clone().into();
    }
    let links: Vec<Value> = notice
        .links
        .iter()
        .map(|l| json!({ "href": l.url, "text": render::truncate(&l.label, LINK_TEXT_MAX) }))
        .collect();
    json!({
        "event_action": Action::Trigger.as_str(),
        "dedup_key": render::truncate(&notice.dedupe_key, DEDUP_KEY_MAX),
        "payload": payload,
        "links": links,
        "client": cx.instance_name,
        "client_url": cx.console_url,
    })
}

#[async_trait]
impl NotifyChannel for Paging {
    fn kind(&self) -> &'static str {
        "paging"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "endpoint": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The paging service's Events API v2 URL." },
                "routing_key": { "type": "string", "minLength": 20, "maxLength": 64, "description": "The service's routing (integration) key (a secret)." }
            },
            "required": ["endpoint", "routing_key"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["routing_key"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        if !config.secret("routing_key").is_some_and(valid_key) {
            return Err("the routing key is missing, or is not 20 to 64 letters and digits".into());
        }
        let endpoint = config
            .text("endpoint")
            .ok_or_else(|| "the events URL is missing".to_owned())?;
        self.reach.check(endpoint).map(|_| ())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let body = match action(notice) {
            Action::Trigger => trigger(notice, cx),
            other => json!({
                "event_action": other.as_str(),
                "dedup_key": render::truncate(&notice.dedupe_key, DEDUP_KEY_MAX),
            }),
        };
        let text = match action(notice) {
            Action::Acknowledge => format!("Acknowledged: {}", render::to_plain(notice)),
            _ => render::to_plain(notice),
        };
        Payload { body, text }
    }

    /// Not reached through the router (the channel tracks conditions, so it is sent each notice
    /// alone); a sent digest triggers one incident listing them.
    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let worst = notices
            .iter()
            .map(|n| n.severity)
            .max_by_key(|s| match s {
                Severity::Critical => 3,
                Severity::Warning => 2,
                Severity::Info => 1,
                Severity::Success => 0,
            })
            .unwrap_or(Severity::Info);
        let titles: Vec<String> = notices.iter().take(20).map(|n| n.title.clone()).collect();
        let summary = format!("{} notifications from {}", notices.len(), cx.instance_name);
        let key = notices
            .first()
            .map(|n| format!("digest:{}", n.group_key))
            .unwrap_or_default();
        Payload {
            body: json!({
                "event_action": Action::Trigger.as_str(),
                "dedup_key": render::truncate(&key, DEDUP_KEY_MAX),
                "payload": {
                    "summary": summary,
                    "source": cx.instance_name,
                    "severity": severity(worst),
                    "custom_details": { "notices": titles },
                },
                "client": cx.instance_name,
                "client_url": cx.console_url,
            }),
            text: format!("{summary}\n{}", titles.join("\n")),
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        _idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        self.validate(config).map_err(NotifyError::Permanent)?;
        let url = self
            .reach
            .check(config.text("endpoint").unwrap_or_default())
            .map_err(NotifyError::Permanent)?;
        let mut body = payload.body.clone();
        body["routing_key"] = config.secret("routing_key").unwrap_or_default().into();
        send::request(&self.reach, url, body.to_string())
            .await?
            .classify(Some("/dedup_key"))
    }

    fn limits(&self) -> RateLimit {
        // The Events API takes about 120 events a minute per routing key.
        RateLimit {
            sends: 2,
            per: Duration::from_secs(1),
        }
    }

    fn tracks_conditions(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::valid_key;

    #[test]
    fn routing_keys_have_their_shape() {
        assert!(valid_key("abcdefghijklmnopqrstuvwxyz012345"));
        assert!(!valid_key("short"));
        assert!(!valid_key("abcdefghijklmnopqrstuvwxyz01234!"));
    }
}
