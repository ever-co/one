//! The scenarios every provider passes against a local fixture (A-H17-2, plan §2): it renders
//! every sample notice and a digest without leaking its own secrets, sends, and maps the answers
//! `429` (with `Retry-After`), `401`, `403`, `404`, `410` and `5xx` the same way as every other
//! provider ([`crate::http::classify`]).

use std::time::Duration;

use serde_json::Value;
use time::macros::datetime;

use crate::{
    Field, Link, Notice, NoticeState, NotifyChannel, NotifyError, RenderCx, ResolvedConfig,
    Severity,
};

/// What a provider's test stands up for the scenarios: a local server shaped like the provider's
/// API (or, for providers with no wire, an in-memory one).
pub trait Fixture: Send + Sync {
    /// A configuration that reaches this fixture, its secrets included.
    fn config(&self) -> ResolvedConfig;

    /// Answers the next send with `status`, and `Retry-After` when given.
    fn answer_next(&self, status: u16, retry_after: Option<&str>);

    /// How many sends it has received.
    fn received(&self) -> usize;
}

/// The context the scenarios render with.
#[must_use]
pub fn render_cx() -> RenderCx {
    RenderCx {
        instance_name: "Ever One".into(),
        console_url: "https://app.example.test".into(),
    }
}

/// One notice per severity, with fields and links, and a resolution: the families every render
/// golden covers.
#[must_use]
pub fn samples() -> Vec<Notice> {
    let notice = |event: &str, category: &str, severity, state, title: &str| Notice {
        id: format!("ntc_{event}"),
        event_type: event.into(),
        category: category.into(),
        severity,
        title: title.into(),
        summary: "The health check of web failed three times in a row.".into(),
        fields: vec![
            Field {
                label: "Project".into(),
                value: "shop".into(),
            },
            Field {
                label: "Environment".into(),
                value: "production".into(),
            },
        ],
        links: vec![Link {
            label: "View in Ever One".into(),
            url: "https://app.example.test/projects/shop/deployments/dpl_1".into(),
        }],
        workspace: "ws_1".into(),
        project: Some("prj_1".into()),
        environment: Some("env_1".into()),
        resource: Some("res_1".into()),
        actor: None,
        occurred_at: datetime!(2026-11-23 10:00 UTC),
        dedupe_key: format!("ws_1:{event}:res_1"),
        group_key: format!("ws_1:{event}"),
        state,
        covers: Vec::new(),
    };
    vec![
        notice(
            "deployment.started",
            "deployments",
            Severity::Info,
            NoticeState::None,
            "Deployment of web started",
        ),
        notice(
            "deployment.succeeded",
            "deployments",
            Severity::Success,
            NoticeState::None,
            "web is live",
        ),
        notice(
            "alert.firing",
            "alerts",
            Severity::Warning,
            NoticeState::Open,
            "CPU above 90 % on web",
        ),
        notice(
            "deployment.failed",
            "deployments",
            Severity::Critical,
            NoticeState::None,
            "Deployment of web failed",
        ),
        notice(
            "alert.resolved",
            "alerts",
            Severity::Success,
            NoticeState::Resolved,
            "CPU back to normal on web",
        ),
    ]
}

fn leaks(payload: &Value, text: &str, config: &ResolvedConfig) -> Option<String> {
    let body = payload.to_string();
    config
        .secrets
        .iter()
        .filter(|(_, v)| v.len() >= 6)
        .find(|(_, v)| body.contains(v.as_str()) || text.contains(v.as_str()))
        .map(|(k, _)| k.clone())
}

/// Runs every scenario against `fixture`.
///
/// # Errors
/// The first scenario that failed, described.
pub async fn run(channel: &dyn NotifyChannel, fixture: &dyn Fixture) -> Result<(), String> {
    let kind = channel.kind();
    if kind.is_empty() {
        return Err("the kind is empty".into());
    }
    if !channel.config_schema().is_object() {
        return Err(format!("{kind}: the configuration schema is not an object"));
    }
    let config = fixture.config();
    channel
        .validate(&config)
        .map_err(|e| format!("{kind}: the fixture's configuration is refused: {e}"))?;
    let cx = render_cx();
    let notices = samples();
    for notice in &notices {
        let payload = channel.render(notice, &cx);
        if payload.body.is_null() || payload.text.trim().is_empty() {
            return Err(format!("{kind}: `{}` renders nothing", notice.event_type));
        }
        if let Some(secret) = leaks(&payload.body, &payload.text, &config) {
            return Err(format!(
                "{kind}: the rendered `{}` carries the secret `{secret}`",
                notice.event_type
            ));
        }
    }
    let digest = channel.render_digest(&notices, &cx);
    if digest.body.is_null() || digest.text.trim().is_empty() {
        return Err(format!("{kind}: the digest renders nothing"));
    }
    if let Some(secret) = leaks(&digest.body, &digest.text, &config) {
        return Err(format!("{kind}: the digest carries the secret `{secret}`"));
    }

    let payload = channel.render(&notices[3], &cx);
    let before = fixture.received();
    fixture.answer_next(200, None);
    channel
        .send(&payload, &config, "dlv_conformance_1")
        .await
        .map_err(|e| format!("{kind}: a send the fixture accepts failed: {e}"))?;
    if fixture.received() != before + 1 {
        return Err(format!("{kind}: the fixture did not receive the send"));
    }

    fixture.answer_next(429, Some("7"));
    match channel.send(&payload, &config, "dlv_conformance_2").await {
        Err(NotifyError::Transient {
            retry_after: Some(after),
            ..
        }) if after == Duration::from_secs(7) => {}
        other => return Err(format!("{kind}: 429 with Retry-After 7 answered {other:?}")),
    }
    for (status, want) in [
        (401, NotifyError::Unauthorized),
        (403, NotifyError::Unauthorized),
        (404, NotifyError::Gone),
        (410, NotifyError::Gone),
    ] {
        fixture.answer_next(status, None);
        let got = channel.send(&payload, &config, "dlv_conformance_3").await;
        if got.as_ref().err() != Some(&want) {
            return Err(format!("{kind}: {status} answered {got:?}, not {want:?}"));
        }
    }
    fixture.answer_next(503, None);
    match channel.send(&payload, &config, "dlv_conformance_4").await {
        Err(NotifyError::Transient { .. }) => Ok(()),
        other => Err(format!("{kind}: 503 answered {other:?}")),
    }
}
