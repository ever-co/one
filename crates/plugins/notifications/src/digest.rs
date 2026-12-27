//! Digests and quiet hours (spec 038 / H17 decisions 24 and 25).
//!
//! - A rule's `delivery: digest` (or `both`) puts a notice that is not critical in its channel's
//!   digest: a `p_notifications.digest_items` row due at the channel's next digest time, hourly at
//!   :00 or daily at a local time ([`Cadence`]). A person's email digest follows their
//!   preferences' digest time and timezone; a team channel's, its `digest` setting (hourly by
//!   default).
//! - Quiet hours ([`Quiet`]: a local start and end, the days they start on, a time zone) hold
//!   what would go at once, except a critical notice when `critical_bypass` is on (the default):
//!   it waits as a catch-up item due when they end. A person's apply to their email; a team
//!   channel may have its own.
//! - `notify.digest` sends one (channel, person) digest when it is due: at most 40 items, by
//!   severity then project, and a line for the rest; an empty one is not sent. A team channel's
//!   held deliveries are then `sent`.
//!
//! Local times go through the schedule contract's DST-aware [`Cron`], so a daily digest at 08:00
//! is at 08:00 local on either side of a change of the clock.

use std::fmt::Write as _;

use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError};
use ever_one_mail_api::Message;
use ever_one_notify_api::{Link, Notice, NoticeState, NotifyError, Sent, Severity, render};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_schedule_api::{Cron, Zone};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::deliver::Deliver;
use crate::{PgConnection, upstream};

/// The digest job's kind.
pub(crate) const DIGEST_JOB: &str = "notify.digest";

/// Decision 24: the most items a digest lists.
pub(crate) const DIGEST_MAX: usize = 40;

/// The days quiet hours may start on, as the schedule grammar numbers them (0 is Sunday).
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// A time of day, `HH:MM`.
fn time_of_day(text: &str) -> Option<(u32, u32)> {
    let (h, m) = text.split_once(':')?;
    let (h, m) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// The zone named `name`, else UTC.
fn zone(name: Option<&str>) -> Zone {
    name.and_then(|n| Zone::parse(n).ok()).unwrap_or(Zone::UTC)
}

/// Checks a digest setting as a channel or a person writes it: `{"cadence": "hourly"}` or
/// `{"cadence": "daily", "at": "HH:MM"}`, with an optional IANA `timezone`.
///
/// # Errors
/// What is wrong, in words a person can act on.
pub(crate) fn check_digest(setting: &Value) -> Result<(), String> {
    let at = setting.get("at").and_then(Value::as_str);
    match setting.get("cadence").and_then(Value::as_str) {
        Some("hourly") => {}
        Some("daily") if at.and_then(time_of_day).is_some() => {}
        Some("daily") => return Err("a daily digest names its time, `\"at\": \"08:00\"`".into()),
        _ => return Err("a digest's `cadence` is `hourly` or `daily`".into()),
    }
    check_zone(setting)
}

/// Checks quiet hours as a channel or a person writes them (see [`Quiet::of`]).
///
/// # Errors
/// What is wrong, in words a person can act on.
pub(crate) fn check_quiet(setting: &Value) -> Result<(), String> {
    if Quiet::of(Some(setting), None).is_none() {
        return Err(
            "quiet hours are `{\"start\": \"22:00\", \"end\": \"07:00\"}`, two different times, \
             with optional `days` (`mon` … `sun`), `critical_bypass` and `timezone`"
                .into(),
        );
    }
    check_zone(setting)
}

/// An optional `timezone` must name an IANA zone.
fn check_zone(setting: &Value) -> Result<(), String> {
    match setting.get("timezone") {
        None => Ok(()),
        Some(Value::String(name)) if Zone::parse(name).is_ok() => Ok(()),
        Some(other) => Err(format!("`timezone` {other} is not a time zone")),
    }
}

/// When a digest goes: hourly at :00, or daily at a local time.
#[derive(Debug, Clone)]
pub(crate) struct Cadence {
    cron: Option<Cron>,
    zone: Zone,
}

impl Cadence {
    /// From `{"cadence": "hourly" | "daily", "at": "HH:MM"}` in `zone` (hourly when unreadable).
    pub(crate) fn of(setting: Option<&Value>, zone_name: Option<&str>) -> Self {
        let daily = setting
            .filter(|s| s.get("cadence").and_then(Value::as_str) == Some("daily"))
            .and_then(|s| s.get("at").and_then(Value::as_str))
            .and_then(time_of_day);
        let text = daily.map_or_else(|| "0 * * * *".to_owned(), |(h, m)| format!("{m} {h} * * *"));
        Self {
            cron: Cron::parse(&text).ok(),
            zone: zone(zone_name),
        }
    }

    /// The first digest time after `at`.
    pub(crate) fn next_after(&self, at: OffsetDateTime) -> Option<OffsetDateTime> {
        self.cron.as_ref()?.next_after(at, self.zone)
    }
}

/// Quiet hours: from a local start to a local end (the next day when it is earlier), starting on
/// the days named.
#[derive(Debug, Clone)]
pub(crate) struct Quiet {
    start: Cron,
    end: Cron,
    zone: Zone,
    /// Whether a critical notice passes.
    pub(crate) critical_bypass: bool,
}

impl Quiet {
    /// From `{"start": "22:00", "end": "07:00", "days": ["mon", …], "critical_bypass": true,
    /// "timezone": "Europe/Berlin"}`; the `timezone` field, else `zone_name`, else UTC. `None`
    /// when there are none (or they start and end at once).
    pub(crate) fn of(setting: Option<&Value>, zone_name: Option<&str>) -> Option<Self> {
        let setting = setting.filter(|s| s.is_object())?;
        let start = time_of_day(setting.get("start")?.as_str()?)?;
        let end = time_of_day(setting.get("end")?.as_str()?)?;
        if start == end {
            return None;
        }
        let days: Vec<usize> = match setting.get("days").and_then(Value::as_array) {
            Some(named) => named
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|d| DAYS.iter().position(|n| d.eq_ignore_ascii_case(n)))
                .collect(),
            None => (0..7).collect(),
        };
        if days.is_empty() {
            return None;
        }
        // Overnight hours end on the day after the one they start on.
        let shift = usize::from(end < start);
        let list = |by: usize| {
            days.iter()
                .map(|d| ((d + by) % 7).to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let start_cron = Cron::parse(&format!("{} {} * * {}", start.1, start.0, list(0))).ok()?;
        let end_cron = Cron::parse(&format!("{} {} * * {}", end.1, end.0, list(shift))).ok()?;
        let named = setting
            .get("timezone")
            .and_then(Value::as_str)
            .or(zone_name);
        Some(Self {
            start: start_cron,
            end: end_cron,
            zone: zone(named),
            critical_bypass: setting
                .get("critical_bypass")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        })
    }

    /// When the quiet hours `at` falls in end; `None` when it falls in none: inside, the next end
    /// comes before the next start.
    pub(crate) fn ends_after(&self, at: OffsetDateTime) -> Option<OffsetDateTime> {
        let end = self.end.next_after(at, self.zone)?;
        let start = self.start.next_after(at, self.zone);
        start.is_none_or(|s| end < s).then_some(end)
    }

    /// Whether `notice` waits for them to end, and until when.
    pub(crate) fn holds(&self, notice: &Notice) -> Option<OffsetDateTime> {
        if self.critical_bypass && notice.severity == Severity::Critical {
            return None;
        }
        self.ends_after(notice.occurred_at)
    }
}

/// Puts `notice` in the digest of (`channel`, `account`; `""` for a team channel) due at `due`,
/// and queues that digest's job (once).
///
/// # Errors
/// When the item or the job cannot be written.
pub(crate) async fn hold(
    tx: &mut PgConnection,
    channel: &str,
    account: &str,
    notice: &str,
    due: OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_notifications.digest_items (channel_id, notice_id, account_id, due_at)
         VALUES ($1, $2, $3, $4) ON CONFLICT (channel_id, notice_id, account_id) DO NOTHING",
    )
    .bind(channel)
    .bind(notice)
    .bind(account)
    .bind(due)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;
    let due_s = due.unix_timestamp();
    let job = JobSpec::at(
        DIGEST_JOB,
        json!({ "channel": channel, "account": account, "due": due_s }),
        due,
    );
    let once = format!("{DIGEST_JOB}:{channel}:{account}:{due_s}");
    ever_one_db::enqueue_job_once(tx, &job, &once)
        .await
        .map_err(OneError::from)?;
    Ok(())
}

/// The notice that ends a digest longer than [`DIGEST_MAX`]: how many more, and where they are.
fn the_rest(more: usize, first: &Notice, console_url: &str) -> Notice {
    Notice {
        id: format!("{}_more", first.id),
        event_type: "notify.digest".into(),
        category: first.category.clone(),
        severity: Severity::Info,
        title: format!("and {more} more"),
        summary: String::new(),
        fields: Vec::new(),
        links: vec![Link {
            label: "See them all".into(),
            url: format!("{console_url}/notifications"),
        }],
        workspace: first.workspace.clone(),
        project: None,
        environment: None,
        resource: None,
        actor: None,
        occurred_at: first.occurred_at,
        dedupe_key: String::new(),
        group_key: String::new(),
        state: NoticeState::None,
        covers: Vec::new(),
    }
}

/// A person's digest email.
pub(crate) fn digest_email(notices: &[Notice], more: usize, to: &str, instance: &str) -> Message {
    let mut html = format!(
        "<h2 style=\"margin:0 0 8px\">{} notices from {}</h2><ul>",
        notices.len() + more,
        render::escape_html(instance)
    );
    let mut text = String::new();
    for n in notices {
        let word = match n.severity {
            Severity::Critical => "Critical",
            Severity::Warning => "Warning",
            Severity::Success => "Success",
            Severity::Info => "Info",
        };
        let title = render::escape_html(&n.title);
        match n.links.first() {
            Some(link) => {
                let _ = write!(
                    html,
                    "<li>[{word}] <a href=\"{}\">{title}</a></li>",
                    render::escape_html(&link.url)
                );
            }
            None => {
                let _ = write!(html, "<li>[{word}] {title}</li>");
            }
        }
        let _ = writeln!(text, "[{word}] {}", n.title);
    }
    html.push_str("</ul>");
    if more > 0 {
        let _ = write!(html, "<p>and {more} more in your notifications.</p>");
        let _ = writeln!(text, "and {more} more in your notifications.");
    }
    let _ = write!(
        html,
        "<p style=\"color:#666;font-size:12px\">From {}. Change when digests come in your \
         notification settings.</p>",
        render::escape_html(instance)
    );
    Message {
        to: to.to_owned(),
        subject: format!("Your digest: {} notices", notices.len() + more),
        html,
        text,
        tag: Some("notice.digest".into()),
        ..Message::default()
    }
}

/// `notify.digest`: one (channel, person) digest (decision 24) or catch-up (decision 25).
pub(crate) struct Digest(pub(crate) Deliver);

impl Digest {
    /// Sends the items of (`channel`, `account`) due by `due`. `Ok(Some(reason))`: a transient
    /// failure, to be tried again. It claims them, sends with no transaction open, then removes
    /// them (a team channel's held deliveries become `sent`). The claim keeps two due digests of
    /// one channel, run at once, from listing a notice twice; what is not sent is handed back.
    async fn send(
        &self,
        channel: &str,
        account: &str,
        due: OffsetDateTime,
    ) -> Result<Option<String>, OneError> {
        let d = &self.0;
        // Rows another run claimed are locked until it commits, then skipped by the recheck.
        let items: Vec<(String, Value)> = sqlx::query_as(
            "WITH claimed AS (
                UPDATE p_notifications.digest_items
                   SET claimed_until = now() + interval '2 minutes'
                 WHERE channel_id = $1 AND account_id = $2 AND due_at <= $3
                   AND (claimed_until IS NULL OR claimed_until < now())
             RETURNING notice_id)
             SELECT n.id, n.body FROM claimed c
               JOIN p_notifications.notices n ON n.id = c.notice_id
              ORDER BY CASE n.severity WHEN 'critical' THEN 0 WHEN 'warning' THEN 1
                                       WHEN 'success' THEN 2 ELSE 3 END,
                       n.subject ->> 'project' NULLS LAST, n.occurred_at, n.id",
        )
        .bind(channel)
        .bind(account)
        .bind(due)
        .fetch_all(&d.pool)
        .await
        .map_err(upstream)?;
        if items.is_empty() {
            // Another run holds them: once it is done there is nothing left; if it stopped, its
            // claim lapses and this job takes them on a later try.
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM p_notifications.digest_items
                                 WHERE channel_id = $1 AND account_id = $2 AND due_at <= $3)",
            )
            .bind(channel)
            .bind(account)
            .bind(due)
            .fetch_one(&d.pool)
            .await
            .map_err(upstream)?;
            return Ok(held.then(|| "another run is sending this digest".to_owned()));
        }
        let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
        let outcome = self.send_claimed(channel, account, due, &items, &ids).await;
        if !matches!(outcome, Ok(None)) {
            // Not sent: hand them back for the next try (or the next digest).
            sqlx::query(
                "UPDATE p_notifications.digest_items SET claimed_until = NULL
                  WHERE channel_id = $1 AND account_id = $2 AND notice_id = ANY($3)",
            )
            .bind(channel)
            .bind(account)
            .bind(ids.as_slice())
            .execute(&d.pool)
            .await
            .map_err(upstream)?;
        }
        outcome
    }

    /// [`Digest::send`] once the items are claimed.
    async fn send_claimed(
        &self,
        channel: &str,
        account: &str,
        due: OffsetDateTime,
        items: &[(String, Value)],
        ids: &[&str],
    ) -> Result<Option<String>, OneError> {
        let d = &self.0;
        let notices = items
            .iter()
            .take(DIGEST_MAX)
            .map(|(_, body)| serde_json::from_value::<Notice>(body.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| OneError::internal(e.to_string()))?;
        let more = items.len().saturating_sub(DIGEST_MAX);
        let found: Option<(String, String, Value, Option<String>)> = sqlx::query_as(
            "SELECT kind, state, config, secret_sealed FROM p_notifications.channels WHERE id = $1",
        )
        .bind(channel)
        .fetch_optional(&d.pool)
        .await
        .map_err(upstream)?;
        let mut tx = d.pool.begin().await.map_err(upstream)?;
        let sent = match found {
            None => None,
            Some((kind, _, config, _)) if kind == "email" => {
                // A person's digest: one sealed email to their primary address.
                let to: Option<String> = sqlx::query_scalar(
                    "SELECT e.email FROM one_emails e JOIN one_accounts a ON a.id = e.account_id
                      WHERE e.account_id = $1 AND e.is_primary AND a.deleted_at IS NULL",
                )
                .bind(account)
                .fetch_optional(&mut *tx)
                .await
                .map_err(upstream)?;
                if let Some(to) = to {
                    let mut message = digest_email(&notices, more, &to, &d.cx.instance_name);
                    // Through the team's own server or account, as the channel's notices go.
                    message.via = crate::via::of(channel, &config);
                    let job = message.sealed_job(d.sealer.as_ref())?;
                    ever_one_db::enqueue_job(&mut tx, &job)
                        .await
                        .map_err(OneError::from)?;
                }
                None
            }
            Some((_, state, _, _)) if state == "disabled" => Some(Err(NotifyError::Permanent(
                "the channel is disabled".into(),
            ))),
            Some((kind, _, config, sealed)) => {
                // A team channel's: the kind's digest, sent with no transaction open.
                tx.commit().await.map_err(upstream)?;
                let attempt = match d.channels.get(&kind) {
                    None => Err(NotifyError::Permanent(format!("no provider of `{kind}`"))),
                    Some(provider) => {
                        let config = d
                            .config_for(&kind, channel, &config, sealed.as_deref())
                            .await?;
                        let mut listed = notices.clone();
                        if let Some(first) = notices.first().filter(|_| more > 0) {
                            listed.push(the_rest(more, first, &d.cx.console_url));
                        }
                        let payload = provider.render_digest(&listed, &d.cx);
                        let key = format!("digest_{channel}_{}", due.unix_timestamp());
                        provider.send(&payload, &config, &key).await
                    }
                };
                if let Err(NotifyError::Transient { reason, .. }) = &attempt {
                    return Ok(Some(reason.clone()));
                }
                tx = d.pool.begin().await.map_err(upstream)?;
                Some(attempt)
            }
        };
        Self::clear(&mut tx, channel, account, ids, sent.as_ref()).await?;
        tx.commit().await.map_err(upstream).map(|()| None)
    }

    /// Once (`channel`, `account`)'s digest of `ids` went (or will, for email): a team channel's
    /// held deliveries take its outcome, the items go, and the channel's answer is followed.
    async fn clear(
        tx: &mut PgConnection,
        channel: &str,
        account: &str,
        ids: &[&str],
        sent: Option<&Result<Sent, NotifyError>>,
    ) -> Result<(), OneError> {
        let (status, error) = match sent {
            Some(Err(e)) => ("failed", Some(e.to_string())),
            _ => ("sent", None),
        };
        sqlx::query(
            "UPDATE p_notifications.deliveries
                SET status = $3, last_error = $4, summarized_at = now()
              WHERE channel_id = $1 AND notice_id = ANY($2) AND status = 'held'",
        )
        .bind(channel)
        .bind(ids)
        .bind(status)
        .bind(error)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        sqlx::query(
            "DELETE FROM p_notifications.digest_items
              WHERE channel_id = $1 AND account_id = $2 AND notice_id = ANY($3)",
        )
        .bind(channel)
        .bind(account)
        .bind(ids)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        if let Some(attempt) = sent {
            Deliver::follow(tx, channel, attempt).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl JobHandler for Digest {
    fn kind(&self) -> &'static str {
        DIGEST_JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let (Some(channel), Some(account), Some(due)) = (
            payload.get("channel").and_then(Value::as_str),
            payload.get("account").and_then(Value::as_str),
            payload
                .get("due")
                .and_then(Value::as_i64)
                .and_then(|t| OffsetDateTime::from_unix_timestamp(t).ok()),
        ) else {
            return JobOutcome::Done;
        };
        match self.send(channel, account, due).await {
            Ok(None) => JobOutcome::Done,
            Ok(Some(reason)) => JobOutcome::Retry(reason),
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use serde_json::json;
    use time::OffsetDateTime;
    use time::macros::datetime;

    use super::{Cadence, Quiet};

    fn berlin_quiet() -> Quiet {
        Quiet::of(
            Some(&json!({ "start": "22:00", "end": "07:00" })),
            Some("Europe/Berlin"),
        )
        .unwrap()
    }

    /// Scenario 3: quiet hours 22:00 to 07:00 Europe/Berlin hold a 23:00 warning until 07:00
    /// local, on both sides of the change of the clock (CEST in March after the change, CET
    /// before; 2026-03-29 02:00 CET becomes 03:00 CEST).
    #[test]
    fn quiet_hours_end_at_local_time_across_a_change_of_the_clock() {
        let q = berlin_quiet();
        // 23:00 CET on 2026-03-28 = 22:00 UTC; the night has the change: 07:00 CEST = 05:00 UTC.
        assert_eq!(
            q.ends_after(datetime!(2026-03-28 22:00 UTC)),
            Some(datetime!(2026-03-29 05:00 UTC))
        );
        // A night before: 07:00 CET = 06:00 UTC.
        assert_eq!(
            q.ends_after(datetime!(2026-03-27 22:00 UTC)),
            Some(datetime!(2026-03-28 06:00 UTC))
        );
        // 12:00 local is outside; 06:59 local is inside.
        assert_eq!(q.ends_after(datetime!(2026-03-28 11:00 UTC)), None);
        assert_eq!(
            q.ends_after(datetime!(2026-03-28 05:59 UTC)),
            Some(datetime!(2026-03-28 06:00 UTC))
        );
        // At the end itself it is over; at the start itself it has begun.
        assert_eq!(q.ends_after(datetime!(2026-03-28 06:00 UTC)), None);
        assert_eq!(
            q.ends_after(datetime!(2026-03-28 21:00 UTC)),
            Some(datetime!(2026-03-29 05:00 UTC))
        );
    }

    /// Days name the nights they start on: Monday to Friday nights, so Saturday noon is not
    /// quiet but the early hours of Saturday are.
    #[test]
    fn quiet_hours_start_on_the_days_named() {
        let q = Quiet::of(
            Some(&json!({ "start": "22:00", "end": "07:00", "days": ["mon", "tue", "wed", "thu", "fri"] })),
            None,
        )
        .unwrap();
        // 2026-11-28 is a Saturday.
        assert_eq!(
            q.ends_after(datetime!(2026-11-28 03:00 UTC)),
            Some(datetime!(2026-11-28 07:00 UTC))
        );
        assert_eq!(q.ends_after(datetime!(2026-11-28 12:00 UTC)), None);
        assert_eq!(
            q.ends_after(datetime!(2026-11-28 23:00 UTC)),
            None,
            "Saturday night"
        );
        assert_eq!(
            q.ends_after(datetime!(2026-11-29 23:00 UTC)),
            None,
            "Sunday night"
        );
        assert_eq!(
            q.ends_after(datetime!(2026-11-30 23:00 UTC)),
            Some(datetime!(2026-12-01 07:00 UTC)),
            "Monday night"
        );
        // Same-day hours, and none at all.
        let day = Quiet::of(Some(&json!({ "start": "09:00", "end": "17:00" })), None).unwrap();
        assert_eq!(
            day.ends_after(datetime!(2026-11-28 10:00 UTC)),
            Some(datetime!(2026-11-28 17:00 UTC))
        );
        assert_eq!(day.ends_after(datetime!(2026-11-28 18:00 UTC)), None);
        assert!(Quiet::of(None, None).is_none());
        assert!(Quiet::of(Some(&json!({ "start": "07:00", "end": "07:00" })), None).is_none());
    }

    /// A critical notice passes quiet hours unless `critical_bypass` is off.
    #[test]
    fn criticals_bypass_unless_told_not_to() {
        let mut notice = ever_one_notify_api::conformance::samples().remove(3);
        notice.occurred_at = datetime!(2026-11-28 23:00 UTC);
        notice.severity = ever_one_notify_api::Severity::Critical;
        let q = Quiet::of(Some(&json!({ "start": "22:00", "end": "07:00" })), None).unwrap();
        assert_eq!(q.holds(&notice), None);
        let strict = Quiet::of(
            Some(&json!({ "start": "22:00", "end": "07:00", "critical_bypass": false })),
            None,
        )
        .unwrap();
        assert_eq!(strict.holds(&notice), Some(datetime!(2026-11-29 07:00 UTC)));
        notice.severity = ever_one_notify_api::Severity::Warning;
        assert_eq!(q.holds(&notice), Some(datetime!(2026-11-29 07:00 UTC)));
    }

    /// Daily at 08:00 local on both sides of each change of the clock (2026-03-29 02:00 CET
    /// becomes 03:00 CEST; 2026-10-25 03:00 CEST becomes 02:00 CET); hourly at :00; an
    /// unreadable setting is hourly.
    #[test]
    fn digests_go_at_their_local_time() {
        let daily = Cadence::of(
            Some(&json!({ "cadence": "daily", "at": "08:00" })),
            Some("Europe/Berlin"),
        );
        assert_eq!(
            daily.next_after(datetime!(2026-03-28 08:00 UTC)),
            Some(datetime!(2026-03-29 06:00 UTC)),
            "the first morning of summer time: 08:00 CEST"
        );
        assert_eq!(
            daily.next_after(datetime!(2026-10-24 07:00 UTC)),
            Some(datetime!(2026-10-25 07:00 UTC)),
            "the first morning of winter time: 08:00 CET"
        );
        let hourly = Cadence::of(None, None);
        assert_eq!(
            hourly.next_after(datetime!(2026-11-28 10:20 UTC)),
            Some(datetime!(2026-11-28 11:00 UTC))
        );
        let odd = Cadence::of(Some(&json!({ "cadence": "daily", "at": "25:00" })), None);
        let at: OffsetDateTime = datetime!(2026-11-28 10:20 UTC);
        assert_eq!(odd.next_after(at), Some(datetime!(2026-11-28 11:00 UTC)));
    }
}
