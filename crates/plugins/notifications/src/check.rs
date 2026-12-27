//! `notifications.channels.check` (hourly; spec 038 / H17 decision 18): a channel failing for
//! 5 days is disabled (`webhooks`' rule), with its reason. For each, in one transaction:
//! `notifications.channel_disabled` goes to the outbox on the team's topic, and the team's owners
//! and admins get an inbox item and an email (whatever the team's rules say: the channel that
//! would carry the news may be the one that stopped). Deliveries to a disabled channel are
//! suppressed; enabling it again is the `notifications.channels.enable` action.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, PendingEvent, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::OutboxWriter;
use ever_one_mail_api::Message;
use ever_one_notify_api::{RenderCx, render};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::{Value, json};
use std::str::FromStr as _;

use crate::{Draft, PgConnection, PgPool, upstream, write};

/// The job's kind.
pub(crate) const CHECK_JOB: &str = "notifications.channels.check";

/// The event that says a channel was disabled.
pub(crate) const DISABLED_EVENT: &str = "notifications.channel_disabled";

/// How long a channel may fail before it is disabled.
pub(crate) const DISABLE_AFTER_DAYS: i32 = 5;

/// Why a channel was disabled.
const REASON: &str = "failing for 5 days";

/// The job.
pub(crate) struct Check {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) cx: RenderCx,
}

/// A channel just disabled.
struct Disabled {
    id: String,
    workspace: String,
    name: String,
    kind: String,
}

/// The email an owner or admin gets about it.
fn email_of(channel: &str, team: &str, to: &str, cx: &RenderCx) -> Message {
    let link = format!("{}/settings/notifications", cx.console_url);
    let text = format!(
        "The notification channel \"{channel}\" of {team} failed for {DISABLE_AFTER_DAYS} days \
         in a row, so it was turned off. Notices no longer go to it. Check its settings and \
         turn it on again: {link}"
    );
    Message {
        to: to.to_owned(),
        subject: render::truncate(
            &format!("[Warning] Notification channel \"{channel}\" was turned off"),
            150,
        ),
        html: format!(
            "<p>{}</p><p><a href=\"{}\">Notification settings</a></p>",
            render::escape_html(&text),
            render::escape_html(&link)
        ),
        text,
        tag: Some("notice.team".into()),
        ..Message::default()
    }
}

impl Check {
    /// Disables the channels failing for 5 days, one transaction each. Returns how many.
    async fn sweep(&self) -> Result<usize, OneError> {
        let mut done = 0;
        loop {
            let mut tx = self.pool.begin().await.map_err(upstream)?;
            // A person's channel (a browser) has no team: it is disabled and shows so in their
            // devices; nobody else is told.
            let row: Option<(String, Option<String>, String, String)> = sqlx::query_as(
                "UPDATE p_notifications.channels SET state = 'disabled', disabled_reason = $1,
                        updated_at = now()
                  WHERE id = (SELECT id FROM p_notifications.channels
                               WHERE state = 'failing'
                                 AND failing_since < now() - make_interval(days => $2)
                               ORDER BY failing_since LIMIT 1 FOR UPDATE SKIP LOCKED)
                  RETURNING id, workspace_id, name, kind",
            )
            .bind(REASON)
            .bind(DISABLE_AFTER_DAYS)
            .fetch_optional(&mut *tx)
            .await
            .map_err(upstream)?;
            let Some((id, workspace, name, kind)) = row else {
                tx.commit().await.map_err(upstream)?;
                return Ok(done);
            };
            if let Some(workspace) = workspace {
                let disabled = Disabled {
                    id,
                    workspace,
                    name,
                    kind,
                };
                self.announce(&mut tx, &disabled).await?;
            }
            tx.commit().await.map_err(upstream)?;
            done += 1;
        }
    }

    /// The event, the owners' and admins' inbox items and their emails.
    async fn announce(&self, tx: &mut PgConnection, d: &Disabled) -> Result<(), OneError> {
        let event = OutboxWriter::append(
            tx,
            &PendingEvent::new(
                format!("team:{}", d.workspace),
                DISABLED_EVENT,
                json!({
                    "workspace_id": d.workspace,
                    "channel_id": d.id,
                    "kind": d.kind,
                    "reason": REASON,
                }),
            ),
        )
        .await
        .map_err(OneError::from)?;
        let team: String = sqlx::query_scalar("SELECT name FROM one_workspaces WHERE id = $1")
            .bind(&d.workspace)
            .fetch_optional(&mut *tx)
            .await
            .map_err(upstream)?
            .unwrap_or_else(|| "your team".into());
        let people: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT m.account_id, e.email FROM one_memberships m
               LEFT JOIN one_emails e ON e.account_id = m.account_id AND e.is_primary
              WHERE m.workspace_id = $1 AND m.role IN ('owner', 'admin')",
        )
        .bind(&d.workspace)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        let workspace = WorkspaceId::from_str(&d.workspace).ok();
        let drafts: Vec<Draft> = people
            .iter()
            .filter_map(|(account, _)| AccountId::from_str(account).ok())
            .map(|account| Draft {
                account,
                workspace,
                kind: DISABLED_EVENT.into(),
                title: render::truncate(
                    &format!("Notification channel \"{}\" was turned off", d.name),
                    200,
                ),
                body: Some(format!(
                    "It failed for {DISABLE_AFTER_DAYS} days in a row. Check its settings and turn \
                     it on again."
                )),
                href: Some("/settings/notifications".into()),
            })
            .collect();
        write(tx, &event.id.to_string(), &drafts).await?;
        for (_, address) in &people {
            let Some(address) = address else { continue };
            let job =
                email_of(&d.name, &team, address, &self.cx).sealed_job(self.sealer.as_ref())?;
            ever_one_db::enqueue_job(tx, &job)
                .await
                .map_err(OneError::from)?;
        }
        Ok(())
    }
}

#[async_trait]
impl JobHandler for Check {
    fn kind(&self) -> &'static str {
        CHECK_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match self.sweep().await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_notify_api::conformance::render_cx;

    use super::email_of;

    #[test]
    fn the_email_names_the_channel_and_escapes_it() {
        let message = email_of("<ops>", "Acme", "dana@example.test", &render_cx());
        assert!(message.subject.contains("\"<ops>\" was turned off"));
        assert!(message.html.contains("&lt;ops&gt;"));
        assert!(!message.html.contains("<ops>"));
        assert!(
            message
                .html
                .contains("https://app.example.test/settings/notifications")
        );
    }
}
