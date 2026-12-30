//! One HTTP exchange to the destination the gateway core authorized. No
//! redirects, retries, pooled connections or app-controlled metadata in reports.

use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

use ever_one_app_gateway_core::{
    AuditLine, Decision, Event, Forward, Upstream, link_body,
    probe::{Order, Outcome, Receipt},
};
use http_body_util::BodyExt as _;
use hyper::http::{HeaderValue, header};
use ring::digest::{self, SHA256};

use super::{Apps, Ctx, open, request, way};
use crate::shell::Nothing;

const MOST: usize = 1024 * 1024;

pub(crate) async fn execute(ctx: &Ctx, token: String, program: &str) -> Receipt {
    let start = Instant::now();
    let id = link_body(token.as_bytes());
    let order = Order::new(token, program.to_owned());
    let deadline = order.deadline().unwrap_or_default();
    let event = Event::Probe(Box::new(order));
    let decision = ctx.shell.event(event, (ctx.clock)(), &mut Nothing).await;
    let (app, outcome) = match decision {
        Ok(Decision::Forward(forward)) => {
            let time = Duration::from_millis(deadline.saturating_sub((ctx.clock)()));
            let within = time
                .min(ctx.limits.answer_time)
                .min(Duration::from_secs(30));
            let result = if within.is_zero() || ctx.cut.is_cancelled() || ctx.local.is_some() {
                Outcome::Refused
            } else {
                tokio::select! {
                    () = ctx.cut.cancelled() => Outcome::Failed,
                    reply = tokio::time::timeout(within, check(ctx, &forward, start)) =>
                        reply.ok().flatten().unwrap_or(Outcome::Failed),
                }
            };
            (Some(forward.open.app), result)
        }
        Ok(Decision::Answer(reply)) if matches!(reply.status, 401 | 403) => (
            None,
            response(
                reply.status,
                start,
                digest::digest(&SHA256, reply.body.as_bytes()),
            ),
        ),
        _ => (None, Outcome::Refused),
    };
    let action = match outcome {
        Outcome::Response { .. } => "test.call.completed",
        Outcome::Refused => "test.call.rejected",
        Outcome::Failed => "test.call.failed",
    };
    let line = AuditLine {
        at: (ctx.clock)(),
        request: id.clone(),
        who: "control".into(),
        app,
        action,
        target: None,
        change: None,
        admin_by_group: false,
    };
    let recorded = ctx.shell.record_probe(line).await;
    let result = if recorded { outcome } else { Outcome::Failed };
    Receipt { id, result }
}

async fn check(ctx: &Ctx, forward: &Forward, start: Instant) -> Option<Outcome> {
    match (&forward.to, &ctx.apps) {
        (Upstream::Service(_), _) => {}
        #[cfg(unix)]
        (Upstream::Port(_), Apps::Inner(_)) => {}
        _ => return None,
    }
    let destination = way(ctx, &forward.to)?;
    let mut req = request(forward, None, false, None).ok()?;
    req.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    let mut send = open(ctx, &destination).await.ok()?;
    let answer = send.send_request(req).await.ok()?;
    let status = answer.status().as_u16();
    if !matches!(status, 200..=299 | 400..=599) || answer.headers().contains_key(header::UPGRADE) {
        return None;
    }
    let mut body = answer.into_body();
    let mut hash = digest::Context::new(&SHA256);
    let mut remaining = MOST;
    while let Some(frame) = body.frame().await {
        let bytes = frame.ok()?.into_data().ok()?;
        remaining = remaining.checked_sub(bytes.len())?;
        hash.update(&bytes);
    }
    Some(response(status, start, hash.finish()))
}

fn response(status: u16, start: Instant, digest: digest::Digest) -> Outcome {
    let mut body_sha256 = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(body_sha256, "{byte:02x}");
    }
    Outcome::Response {
        status,
        milliseconds: u32::try_from(start.elapsed().as_millis()).unwrap_or(u32::MAX),
        body_sha256,
    }
}
