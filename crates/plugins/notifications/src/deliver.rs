//! `notify.deliver` (spec 038 / H17 plan §4): one attempt at one delivery of a notice to a channel.
//! It renders the notice with the channel kind's provider, sends it with the delivery's id as the
//! idempotency key, and records the attempt in the delivery log (decision 20). No transaction is
//! open while it sends ([`Deliver::deliver`]'s three steps).
//!
//! Decision 18: a transient failure is tried again after 5 s, 1 min, 5 min, 30 min, 2 h and 6 h (or
//! when the service's `Retry-After` says, at most 6 h): the job queues the next attempt itself, and
//! after the seventh the delivery is `failed`. A refused credential or a gone destination stops at
//! once and makes the channel failing. A delivery to a disabled channel is `suppressed`. A worker
//! stopped mid-attempt loses nothing: the job's claim grows stale and the attempt runs again with
//! the same idempotency key (A-H17-10); an attempt is recorded only on the delivery as it was
//! read, so a run that was taken over records nothing twice.
//!
//! `email` is this plugin's own kind: a delivery to people renders one message per recipient and
//! queues each as a sealed `mail.send` job, to their primary address.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError, Sealing as _};
use ever_one_crypto::Sealer;
use ever_one_mail_api::Message;
use ever_one_notify_api::{Notice, NotifyChannels, NotifyError, RenderCx, ResolvedConfig, render};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::Value;
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::{PgConnection, PgPool, pace, upstream};

/// The job's kind.
pub(crate) const DELIVER_JOB: &str = "notify.deliver";

/// Decision 18: the wait before each attempt after the first (seven attempts in all).
pub(crate) const RETRIES: [Duration; 6] = [
    Duration::from_secs(5),
    Duration::from_mins(1),
    Duration::from_mins(5),
    Duration::from_mins(30),
    Duration::from_hours(2),
    Duration::from_hours(6),
];

/// The most of a provider's reference the log keeps (decision 20: the first 2 KiB).
const RESPONSE_MAX: usize = 2048;

/// The most grouped deliveries one summary lists; the job runs again for the rest.
pub(crate) const SUMMARY_MAX: i64 = 500;

/// When the attempt after `attempts` failed ones is due, or `None` when they are spent.
/// `Retry-After` (already capped at 6 h) wins over the schedule.
pub(crate) fn next_wait(attempts: i32, retry_after: Option<Duration>) -> Option<Duration> {
    let step = RETRIES.get(usize::try_from(attempts).ok()?.checked_sub(1)?)?;
    Some(retry_after.unwrap_or(*step))
}

/// Queues a delivery again from its first attempt (decision 20's replay; the
/// `notifications.deliveries.replay` action). Returns whether there was one to replay: a
/// delivery that was sent, failed or suppressed. A grouped or pending one is left alone.
///
/// # Errors
/// When it cannot be written.
pub async fn replay(pool: &PgPool, delivery: &str) -> Result<bool, OneError> {
    let mut tx = pool.begin().await.map_err(upstream)?;
    let replayed = sqlx::query(
        "UPDATE p_notifications.deliveries
            SET status = 'pending', attempts = 0, next_attempt_at = now(), last_error = NULL,
                suppressed_reason = NULL
          WHERE id = $1 AND status IN ('sent', 'failed', 'suppressed')",
    )
    .bind(delivery)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?
    .rows_affected()
        > 0;
    if replayed {
        // Whom it addresses (an email delivery's people and confirmed fixed addresses),
        // kept with it: a plugin's role may not read a queued job's payload.
        let addressed: Value =
            sqlx::query_scalar("SELECT addressed FROM p_notifications.deliveries WHERE id = $1")
                .bind(delivery)
                .fetch_one(&mut *tx)
                .await
                .map_err(upstream)?;
        let mut payload = serde_json::json!({ "delivery": delivery });
        if let (Some(map), Value::Object(more)) = (payload.as_object_mut(), addressed) {
            map.extend(more);
        }
        ever_one_db::enqueue_job(
            &mut tx,
            &JobSpec::at(DELIVER_JOB, payload, OffsetDateTime::now_utc()),
        )
        .await
        .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(upstream)?;
    Ok(replayed)
}

/// The job.
#[derive(Clone)]
pub(crate) struct Deliver {
    pub(crate) pool: PgPool,
    pub(crate) channels: NotifyChannels,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) cx: RenderCx,
    /// The installation's VAPID key, handed to every send to a browser.
    pub(crate) push: crate::webpush::Keys,
}

/// The AAD a channel's secrets are sealed under.
pub(crate) fn secret_aad(channel: &str) -> String {
    format!("notify:{channel}")
}

/// An email of one notice: subject, HTML and text (decision 6: HTML and text per category).
pub(crate) fn email_of(notice: &Notice, to: &str, cx: &RenderCx) -> Message {
    let mut html = format!(
        "<h2 style=\"margin:0 0 8px\">{}</h2>",
        render::escape_html(&notice.title)
    );
    if !notice.summary.is_empty() {
        let _ = write!(html, "<p>{}</p>", render::to_html(&notice.summary));
    }
    if !notice.fields.is_empty() {
        html.push_str("<table cellpadding=\"4\">");
        for field in &notice.fields {
            let _ = write!(
                html,
                "<tr><th align=\"left\">{}</th><td>{}</td></tr>",
                render::escape_html(&field.label),
                render::escape_html(&field.value)
            );
        }
        html.push_str("</table>");
    }
    for link in &notice.links {
        let _ = write!(
            html,
            "<p><a href=\"{}\">{}</a></p>",
            render::escape_html(&link.url),
            render::escape_html(&link.label)
        );
    }
    let _ = write!(
        html,
        "<p style=\"color:#666;font-size:12px\">From {}. Change what you receive in your \
         notification settings.</p>",
        render::escape_html(&cx.instance_name)
    );
    let prefix = match notice.severity {
        ever_one_notify_api::Severity::Critical => "[Critical] ",
        ever_one_notify_api::Severity::Warning => "[Warning] ",
        _ => "",
    };
    Message {
        to: to.to_owned(),
        subject: render::truncate(&format!("{prefix}{}", notice.title), 150),
        html,
        text: render::to_plain(notice),
        tag: Some(format!("notice.{}", notice.category)),
        ..Message::default()
    }
}

struct Row {
    notice: Notice,
    channel: String,
    kind: String,
    state: String,
    config: Value,
    secret_sealed: Option<String>,
    attempts: i32,
}

/// What one attempt came to.
type Attempt = Result<ever_one_notify_api::Sent, NotifyError>;

impl Deliver {
    /// The pending delivery `delivery`, its row held until `tx` ends (`None` when it is not
    /// pending, or another run is deciding it).
    async fn load(tx: &mut PgConnection, delivery: &str) -> Result<Option<Row>, OneError> {
        let row = sqlx::query(
            "SELECT n.body, c.id AS channel, c.kind, c.state, c.config, c.secret_sealed, d.attempts
               FROM p_notifications.deliveries d
               JOIN p_notifications.notices n ON n.id = d.notice_id
               JOIN p_notifications.channels c ON c.id = d.channel_id
              WHERE d.id = $1 AND d.status = 'pending'
                FOR UPDATE OF d SKIP LOCKED",
        )
        .bind(delivery)
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?;
        let Some(row) = row else { return Ok(None) };
        let body: Value = row.try_get("body").map_err(upstream)?;
        Ok(Some(Row {
            notice: serde_json::from_value(body).map_err(|e| OneError::internal(e.to_string()))?,
            channel: row.try_get("channel").map_err(upstream)?,
            kind: row.try_get("kind").map_err(upstream)?,
            state: row.try_get("state").map_err(upstream)?,
            config: row.try_get("config").map_err(upstream)?,
            secret_sealed: row.try_get("secret_sealed").map_err(upstream)?,
            attempts: row.try_get("attempts").map_err(upstream)?,
        }))
    }

    /// Marks `delivery` suppressed, with why.
    async fn suppress(tx: &mut PgConnection, delivery: &str, why: &str) -> Result<(), OneError> {
        sqlx::query(
            "UPDATE p_notifications.deliveries SET status = 'suppressed', suppressed_reason = $2
              WHERE id = $1",
        )
        .bind(delivery)
        .bind(why)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Ok(())
    }

    pub(crate) fn resolved(
        &self,
        channel: &str,
        config: &Value,
        sealed: Option<&str>,
    ) -> Result<ResolvedConfig, OneError> {
        let secrets = match sealed {
            Some(sealed) => {
                let plain = self.sealer.open_text(sealed, &secret_aad(channel))?;
                serde_json::from_str(&plain).map_err(|e| OneError::internal(e.to_string()))?
            }
            None => std::collections::BTreeMap::default(),
        };
        Ok(ResolvedConfig {
            config: config.clone(),
            secrets,
        })
    }

    /// What one send to `channel` (of `kind`) is handed: its configuration and secrets, and for a
    /// browser the installation's VAPID key.
    pub(crate) async fn config_for(
        &self,
        kind: &str,
        channel: &str,
        config: &Value,
        sealed: Option<&str>,
    ) -> Result<ResolvedConfig, OneError> {
        let resolved = self.resolved(channel, config, sealed)?;
        if kind == crate::webpush::KIND {
            return self.push.add_to(resolved).await;
        }
        Ok(resolved)
    }

    /// The channel's state follows an answer: a success makes a failing channel active, a
    /// refused credential or a gone destination makes an active one failing. A browser whose
    /// subscription is gone is removed instead: disabled, its keys erased, out of its
    /// person's devices.
    pub(crate) async fn follow(
        tx: &mut PgConnection,
        channel: &str,
        attempt: &Attempt,
    ) -> Result<(), OneError> {
        if matches!(attempt, Err(NotifyError::Gone)) {
            sqlx::query(
                "UPDATE p_notifications.channels
                    SET state = 'disabled', disabled_reason = $3, secret_sealed = NULL,
                        failing_since = NULL, updated_at = now()
                  WHERE id = $1 AND kind = $2",
            )
            .bind(channel)
            .bind(crate::webpush::KIND)
            .bind(crate::webpush::GONE)
            .execute(&mut *tx)
            .await
            .map_err(upstream)?;
        }
        let sql = match attempt {
            Ok(_) => {
                "UPDATE p_notifications.channels
                    SET state = 'active', failing_since = NULL, updated_at = now()
                  WHERE id = $1 AND state = 'failing'"
            }
            Err(NotifyError::Unauthorized | NotifyError::Gone) => {
                "UPDATE p_notifications.channels
                    SET state = 'failing', failing_since = COALESCE(failing_since, now()),
                        updated_at = now()
                  WHERE id = $1 AND state = 'active'"
            }
            Err(_) => return Ok(()),
        };
        sqlx::query(sql)
            .bind(channel)
            .execute(&mut *tx)
            .await
            .map_err(upstream)?;
        Ok(())
    }

    /// Puts off `delivery` by `wait` without counting an attempt (no token yet).
    async fn later(
        tx: &mut PgConnection,
        delivery: &str,
        wait: Duration,
        payload: &Value,
    ) -> Result<(), OneError> {
        let wait_ms = i64::try_from(wait.as_millis()).unwrap_or(i64::MAX);
        sqlx::query(
            "UPDATE p_notifications.deliveries
                SET next_attempt_at = now() + make_interval(secs => $2::bigint / 1000.0)
              WHERE id = $1",
        )
        .bind(delivery)
        .bind(wait_ms)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        let at = OffsetDateTime::now_utc() + wait;
        ever_one_db::enqueue_job(tx, &JobSpec::at(DELIVER_JOB, payload.clone(), at))
            .await
            .map_err(OneError::from)?;
        Ok(())
    }

    /// Queues one sealed email for each of `recipients`' primary addresses and, when `fixed`,
    /// each confirmed fixed address of `channel` (an unconfirmed one gets nothing), through
    /// the team's own server or account when the channel names one; the delivery is sent
    /// when they are queued.
    async fn email(
        &self,
        tx: &mut PgConnection,
        notice: &Notice,
        (channel, config): (&str, &Value),
        recipients: &[String],
        fixed: bool,
    ) -> Result<usize, OneError> {
        let mut addresses: Vec<String> = sqlx::query_scalar(
            "SELECT e.email FROM one_emails e JOIN one_accounts a ON a.id = e.account_id
              WHERE e.account_id = ANY($1) AND e.is_primary AND a.deleted_at IS NULL",
        )
        .bind(recipients)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        if fixed {
            let confirmed: Vec<String> = sqlx::query_scalar(
                "SELECT address FROM p_notifications.email_addresses
                  WHERE channel_id = $1 AND confirmed_at IS NOT NULL ORDER BY address",
            )
            .bind(channel)
            .fetch_all(&mut *tx)
            .await
            .map_err(upstream)?;
            for address in confirmed {
                if !addresses.iter().any(|a| a.eq_ignore_ascii_case(&address)) {
                    addresses.push(address);
                }
            }
        }
        let via = crate::via::of(channel, config);
        for address in &addresses {
            let mut message = email_of(notice, address, &self.cx);
            message.via.clone_from(&via);
            let job = message.sealed_job(self.sealer.as_ref())?;
            ever_one_db::enqueue_job(tx, &job)
                .await
                .map_err(OneError::from)?;
        }
        Ok(addresses.len())
    }

    /// Records one attempt in the log and decides what follows: sent; another attempt queued
    /// (`payload` again, when the schedule says); or failed. The channel's state follows.
    async fn record(
        tx: &mut PgConnection,
        delivery: &str,
        row: &Row,
        attempt: &Attempt,
        latency_ms: i32,
        payload: &Value,
    ) -> Result<(), OneError> {
        let attempts = row.attempts.saturating_add(1);
        let (status, last_status, response, error, wait) = match attempt {
            Ok(sent) => (
                "sent",
                sent.status.map(i32::from),
                sent.provider_ref
                    .as_deref()
                    .map(|r| render::truncate(r, RESPONSE_MAX)),
                None,
                None,
            ),
            Err(NotifyError::Transient {
                reason,
                retry_after,
            }) => match next_wait(attempts, *retry_after) {
                Some(wait) => ("pending", None, None, Some(reason.clone()), Some(wait)),
                None => ("failed", None, None, Some(reason.clone()), None),
            },
            Err(e) => ("failed", None, None, Some(e.to_string()), None),
        };
        let wait_ms = wait.map(|w| i64::try_from(w.as_millis()).unwrap_or(i64::MAX));
        let recorded = sqlx::query(
            "UPDATE p_notifications.deliveries
                SET status = $2, attempts = $3, last_status = $4, last_response = $5,
                    last_error = $6, latency_ms = $7,
                    next_attempt_at = CASE WHEN $8::bigint IS NULL THEN next_attempt_at
                                           ELSE now() + make_interval(secs => $8::bigint / 1000.0)
                                      END
              WHERE id = $1 AND status = 'pending' AND attempts = $9",
        )
        .bind(delivery)
        .bind(status)
        .bind(attempts)
        .bind(last_status)
        .bind(response)
        .bind(&error)
        .bind(latency_ms)
        .bind(wait_ms)
        .bind(row.attempts)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        if recorded.rows_affected() == 0 {
            // Another run of this delivery (a stale claim taken over) recorded its attempt first.
            return Ok(());
        }
        if let Some(wait) = wait {
            let at = OffsetDateTime::now_utc() + wait;
            ever_one_db::enqueue_job(tx, &JobSpec::at(DELIVER_JOB, payload.clone(), at))
                .await
                .map_err(OneError::from)?;
        }
        Self::follow(tx, &row.channel, attempt).await
    }

    /// An `email` delivery's attempt: its messages queued in `tx`.
    async fn attempt_email(
        &self,
        tx: &mut PgConnection,
        row: &Row,
        payload: &Value,
    ) -> Result<Attempt, OneError> {
        let recipients: Vec<String> = payload
            .get("recipients")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let fixed = payload
            .get("fixed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.email(
            tx,
            &row.notice,
            (&row.channel, &row.config),
            &recipients,
            fixed,
        )
        .await?;
        Ok(Ok(ever_one_notify_api::Sent {
            status: None,
            provider_ref: None,
        }))
    }

    /// One attempt through the kind's provider. No transaction is open meanwhile.
    async fn send(&self, row: &Row, delivery: &str) -> Result<Attempt, OneError> {
        let Some(provider) = self.channels.get(&row.kind) else {
            return Ok(Err(NotifyError::Permanent(format!(
                "no provider of `{}` on this installation",
                row.kind
            ))));
        };
        let config = self
            .config_for(
                &row.kind,
                &row.channel,
                &row.config,
                row.secret_sealed.as_deref(),
            )
            .await?;
        let rendered = provider.render(&row.notice, &self.cx);
        Ok(provider.send(&rendered, &config, delivery).await)
    }

    /// One delivery, in three steps. A short transaction decides whether it goes now: it is
    /// suppressed when its channel is disabled, grouped in a burst, or put off until its channel's
    /// bucket has a token (decision 19), and an `email` delivery queues its messages there and
    /// then. A provider's send runs with no transaction open, so a slow service holds neither a
    /// connection nor the outbox horizon. A second short transaction records the attempt.
    async fn deliver(&self, delivery: &str, payload: &Value) -> Result<(), OneError> {
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        let Some(row) = Self::load(&mut tx, delivery).await? else {
            return tx.commit().await.map_err(upstream);
        };
        if row.state == "disabled" {
            Self::suppress(&mut tx, delivery, "the channel is disabled").await?;
            return tx.commit().await.map_err(upstream);
        }
        if row.kind == "email" {
            let attempt = self.attempt_email(&mut tx, &row, payload).await?;
            Self::record(&mut tx, delivery, &row, &attempt, 0, payload).await?;
            return tx.commit().await.map_err(upstream);
        }
        if let Some(provider) = self.channels.get(&row.kind) {
            let group = &row.notice.group_key;
            // A channel that tracks conditions (a paging service) is sent each notice alone.
            let pending = pace::Pending {
                delivery: delivery.to_owned(),
                channel: row.channel.clone(),
                group_key: group.clone(),
            };
            if !provider.tracks_conditions()
                && pace::decide(&mut tx, std::slice::from_ref(&pending))
                    .await?
                    .is_empty()
            {
                return tx.commit().await.map_err(upstream);
            }
            if let Some(wait) = pace::take_token(&mut tx, &row.channel, provider.limits()).await? {
                Self::later(&mut tx, delivery, wait, payload).await?;
                return tx.commit().await.map_err(upstream);
            }
        }
        tx.commit().await.map_err(upstream)?;
        let started = Instant::now();
        let attempt = self.send(&row, delivery).await?;
        let latency = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        Self::record(&mut tx, delivery, &row, &attempt, latency, payload).await?;
        tx.commit().await.map_err(upstream)
    }

    /// Sends `channel`'s grouped deliveries not yet summarised as one message (the kind's
    /// `render_digest`): a burst's (`group` is `None`: every grouped delivery whose group window,
    /// if any, has ended) or one group window's (`group`: its key and end). `Ok(Some(reason))`: a
    /// transient failure, to be tried again. It reads them, sends with no transaction open, and
    /// marks only those still unmarked: a summary that overlaps another run's goes out with the
    /// same idempotency key (`burst_<first id>`). A summary of [`SUMMARY_MAX`] queues the job
    /// again for the rest.
    async fn summarize(
        &self,
        job: &str,
        payload: &Value,
        channel: &str,
        group: Option<(&str, OffsetDateTime)>,
    ) -> Result<Option<String>, OneError> {
        let (group_key, due) = group.unzip();
        // Under the lock its deliveries are grouped under: one grouped before this read is in it,
        // one grouped after is late and queues a message of its own.
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        pace::before_reading(&mut tx, channel, group_key).await?;
        let grouped: Vec<(String, Value)> = sqlx::query_as(
            "SELECT d.id, n.body FROM p_notifications.deliveries d
               JOIN p_notifications.notices n ON n.id = d.notice_id
              WHERE d.channel_id = $1 AND d.status = 'grouped' AND d.summarized_at IS NULL
                AND CASE WHEN $2::text IS NULL
                         THEN d.group_due_at IS NULL OR d.group_due_at <= now()
                         ELSE n.group_key = $2 AND d.group_due_at <= $3 END
              ORDER BY d.created_at, d.id LIMIT $4",
        )
        .bind(channel)
        .bind(group_key)
        .bind(due)
        .bind(SUMMARY_MAX)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        tx.commit().await.map_err(upstream)?;
        let Some((first, _)) = grouped.first() else {
            return Ok(None);
        };
        let key = format!("burst_{first}");
        let (kind, state, config, sealed): (String, String, Value, Option<String>) =
            sqlx::query_as(
                "SELECT kind, state, config, secret_sealed FROM p_notifications.channels
                  WHERE id = $1",
            )
            .bind(channel)
            .fetch_one(&self.pool)
            .await
            .map_err(upstream)?;
        let notices = grouped
            .iter()
            .map(|(_, body)| serde_json::from_value::<Notice>(body.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| OneError::internal(e.to_string()))?;
        let attempt: Attempt = match self.channels.get(&kind) {
            _ if state == "disabled" => {
                Err(NotifyError::Permanent("the channel is disabled".into()))
            }
            None => Err(NotifyError::Permanent(format!("no provider of `{kind}`"))),
            Some(provider) => {
                let config = self
                    .config_for(&kind, channel, &config, sealed.as_deref())
                    .await?;
                let payload = provider.render_digest(&notices, &self.cx);
                provider.send(&payload, &config, &key).await
            }
        };
        if let Err(NotifyError::Transient { reason, .. }) = &attempt {
            return Ok(Some(reason.clone()));
        }
        let ids: Vec<&str> = grouped.iter().map(|(id, _)| id.as_str()).collect();
        let (last_status, error) = match &attempt {
            Ok(sent) => (sent.status.map(i32::from), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let mut tx = self.pool.begin().await.map_err(upstream)?;
        sqlx::query(
            "UPDATE p_notifications.deliveries
                SET summarized_at = now(), last_status = $2, last_error = $3
              WHERE id = ANY($1) AND summarized_at IS NULL",
        )
        .bind(&ids)
        .bind(last_status)
        .bind(error)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Self::follow(&mut tx, channel, &attempt).await?;
        if i64::try_from(grouped.len()).is_ok_and(|n| n >= SUMMARY_MAX) {
            ever_one_db::enqueue_job(
                &mut tx,
                &JobSpec::at(job, payload.clone(), OffsetDateTime::now_utc()),
            )
            .await
            .map_err(OneError::from)?;
        }
        tx.commit().await.map_err(upstream).map(|()| None)
    }
}

/// `notify.burst`: a burst's summary (decision 19).
pub(crate) struct Burst(pub(crate) Deliver);

#[async_trait]
impl JobHandler for Burst {
    fn kind(&self) -> &'static str {
        pace::BURST_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Some(channel) = payload.get("channel").and_then(Value::as_str) else {
            return JobOutcome::Done;
        };
        match self
            .0
            .summarize(pace::BURST_JOB, &payload, channel, None)
            .await
        {
            Ok(None) => JobOutcome::Done,
            Ok(Some(reason)) => JobOutcome::Retry(reason),
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

/// `notify.group`: one group window's message (decision 22).
pub(crate) struct Group(pub(crate) Deliver);

#[async_trait]
impl JobHandler for Group {
    fn kind(&self) -> &'static str {
        pace::GROUP_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let (Some(channel), Some(key), Some(due)) = (
            payload.get("channel").and_then(Value::as_str),
            payload.get("group_key").and_then(Value::as_str),
            payload
                .get("due")
                .and_then(Value::as_i64)
                .and_then(|t| OffsetDateTime::from_unix_timestamp(t).ok()),
        ) else {
            return JobOutcome::Done;
        };
        let group = Some((key, due));
        match self
            .0
            .summarize(pace::GROUP_JOB, &payload, channel, group)
            .await
        {
            Ok(None) => JobOutcome::Done,
            Ok(Some(reason)) => JobOutcome::Retry(reason),
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

#[async_trait]
impl JobHandler for Deliver {
    fn kind(&self) -> &'static str {
        DELIVER_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Some(delivery) = payload.get("delivery").and_then(Value::as_str) else {
            return JobOutcome::Done;
        };
        match self.deliver(delivery, &payload).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_notify_api::conformance::{render_cx, samples};

    use std::time::Duration;

    use super::{email_of, next_wait};

    #[test]
    fn retries_follow_the_schedule_and_retry_after_wins() {
        let waits: Vec<Option<Duration>> = (1..=7).map(|n| next_wait(n, None)).collect();
        assert_eq!(
            waits,
            [5, 60, 300, 1800, 7200, 21_600]
                .map(|s| Some(Duration::from_secs(s)))
                .into_iter()
                .chain([None])
                .collect::<Vec<_>>()
        );
        assert_eq!(
            next_wait(1, Some(Duration::from_secs(42))),
            Some(Duration::from_secs(42))
        );
        assert_eq!(next_wait(7, Some(Duration::from_secs(42))), None);
        assert_eq!(next_wait(0, None), None);
    }

    #[test]
    fn an_email_carries_the_notice_and_escapes_it() {
        let mut notice = samples().remove(3);
        notice.title = "Deploy of <web> failed".into();
        let message = email_of(&notice, "dana@example.test", &render_cx());
        assert_eq!(message.subject, "[Critical] Deploy of <web> failed");
        assert!(message.html.contains("Deploy of &lt;web&gt; failed"));
        assert!(!message.html.contains("<web>"));
        assert!(message.text.contains("Environment: production"));
        assert_eq!(message.tag.as_deref(), Some("notice.deployments"));
    }
}
