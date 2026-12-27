//! What a person manages for themself (spec 038 / H17 §3.7 items 27 and 28): their
//! preferences, what their digest holds now, and the catalogue of events they choose among. The
//! functions behind the `notifications.preferences.*`, `notifications.catalogue.list` and
//! `notifications.digest.preview` actions and their routes; each acts on the caller's own account
//! only.

use ever_one_core::{AccountId, OneError};
use ever_one_notify_api::{Notice, NotifyEvents, RenderCx};
use ever_one_schedule_api::Zone;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{PgPool, digest, upstream};

/// Reading the catalogue and managing one's own preferences, devices and digest: every member.
pub(crate) const READ: &str = "notifications:read";

/// What a person's setting for an event or a category may be (decision 14).
const SETTINGS: [&str; 4] = ["mute", "in_app", "in_app+email", "+push"];

/// At most this many digest items are shown by a preview.
const PREVIEW_MAX: usize = 50;

/// What a person's own actions need, set at init.
#[derive(Clone)]
pub(crate) struct Personal {
    pub(crate) pool: PgPool,
    pub(crate) events: NotifyEvents,
    pub(crate) cx: RenderCx,
}

/// Present, possibly `null` (to clear), or absent (unchanged).
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A change to a person's preferences: what is given replaces what was.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreferencesPatch {
    /// Per event type or category: `mute`, `in_app`, `in_app+email` or `+push`; the whole map.
    #[serde(default)]
    per_event: Option<Map<String, Value>>,
    #[serde(default)]
    muted_projects: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    quiet_hours: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    digest: Option<Value>,
    #[serde(default)]
    timezone: Option<String>,
}

fn invalid(why: impl Into<String>) -> OneError {
    OneError::invalid(why.into())
}

impl Personal {
    /// A person's preferences, the defaults when they set none.
    pub(crate) async fn preferences(&self, account: AccountId) -> Result<Value, OneError> {
        type Row = (Value, Vec<String>, Option<Value>, Value, String);
        let row: Option<Row> = sqlx::query_as(
            "SELECT per_event, muted_projects, quiet_hours, digest, timezone
               FROM p_notifications.preferences WHERE account_id = $1",
        )
        .bind(account.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(upstream)?;
        let (per_event, muted, quiet, digest_at, zone) = row.unwrap_or_else(|| {
            (
                json!({}),
                Vec::new(),
                None,
                json!({ "cadence": "daily", "at": "08:00" }),
                "UTC".into(),
            )
        });
        Ok(json!({
            "per_event": per_event, "muted_projects": muted, "quiet_hours": quiet,
            "digest": digest_at, "timezone": zone,
        }))
    }

    /// Whether `key` names an event type or a category of the catalogue.
    fn known(&self, key: &str) -> bool {
        self.events.get(key).is_some() || self.events.all().iter().any(|s| s.category == key)
    }

    /// Changes a person's preferences.
    pub(crate) async fn update_preferences(
        &self,
        account: AccountId,
        patch: PreferencesPatch,
    ) -> Result<Value, OneError> {
        let current = self.preferences(account).await?;
        let per_event = match patch.per_event {
            Some(map) => {
                for (key, setting) in &map {
                    if !self.known(key) {
                        return Err(invalid(format!(
                            "`{key}` is neither an event nor a category: see the catalogue"
                        )));
                    }
                    if !setting.as_str().is_some_and(|s| SETTINGS.contains(&s)) {
                        return Err(invalid(format!(
                            "`{key}` is set to `mute`, `in_app`, `in_app+email` or `+push`"
                        )));
                    }
                }
                Value::Object(map)
            }
            None => current["per_event"].clone(),
        };
        let muted = match patch.muted_projects {
            Some(list) => list,
            None => serde_json::from_value(current["muted_projects"].clone()).unwrap_or_default(),
        };
        let quiet = match patch.quiet_hours {
            None => current["quiet_hours"].clone(),
            Some(Value::Null) => Value::Null,
            Some(q) => {
                digest::check_quiet(&q).map_err(invalid)?;
                q
            }
        };
        let digest_at = match patch.digest {
            None => current["digest"].clone(),
            Some(Value::Null) => json!({ "cadence": "daily", "at": "08:00" }),
            Some(d) => {
                digest::check_digest(&d).map_err(invalid)?;
                d
            }
        };
        let zone = match patch.timezone {
            Some(z) if Zone::parse(&z).is_ok() => z,
            Some(z) => return Err(invalid(format!("`{z}` is not a time zone"))),
            None => current["timezone"].as_str().unwrap_or("UTC").to_owned(),
        };
        sqlx::query(
            "INSERT INTO p_notifications.preferences
                 (account_id, per_event, muted_projects, quiet_hours, digest, timezone, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, now())
             ON CONFLICT (account_id) DO UPDATE
                SET per_event = EXCLUDED.per_event, muted_projects = EXCLUDED.muted_projects,
                    quiet_hours = EXCLUDED.quiet_hours, digest = EXCLUDED.digest,
                    timezone = EXCLUDED.timezone, updated_at = now()",
        )
        .bind(account.to_string())
        .bind(&per_event)
        .bind(&muted)
        .bind((!quiet.is_null()).then_some(&quiet))
        .bind(&digest_at)
        .bind(&zone)
        .execute(&self.pool)
        .await
        .map_err(upstream)?;
        self.preferences(account).await
    }

    /// The events a person or a rule chooses among: type, category, default severity, whether
    /// it is on by default, what resolves it, and the fields it shows.
    #[must_use]
    pub(crate) fn catalogue(&self) -> Vec<Value> {
        let mut specs = self.events.all();
        specs.sort_by(|a, b| (a.category, a.event_type).cmp(&(b.category, b.event_type)));
        specs
            .iter()
            .map(|s| {
                json!({
                    "event_type": s.event_type, "category": s.category,
                    "default_severity": s.default_severity.as_str(),
                    "default_on": s.default_on, "title": s.title,
                    "resolved_by": s.resolved_by,
                    "fields": s.fields.iter().map(|(_, label)| *label).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    /// What a person's next digests hold now, as the email would show it: how many items, when
    /// the first is due, and the text.
    pub(crate) async fn digest_preview(&self, account: AccountId) -> Result<Value, OneError> {
        let rows: Vec<(Value, String)> = sqlx::query_as(
            "SELECT n.body, di.due_at::text FROM p_notifications.digest_items di
               JOIN p_notifications.notices n ON n.id = di.notice_id
              WHERE di.account_id = $1
              ORDER BY di.due_at, n.occurred_at, n.id",
        )
        .bind(account.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(upstream)?;
        let count = rows.len();
        let first_due = rows.first().map(|(_, due)| due.clone());
        let notices = rows
            .into_iter()
            .take(PREVIEW_MAX)
            .map(|(body, _)| serde_json::from_value::<Notice>(body))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| OneError::internal(e.to_string()))?;
        let more = count.saturating_sub(notices.len());
        let message = digest::digest_email(&notices, more, "you", &self.cx.instance_name);
        Ok(json!({
            "items": count, "first_due_at": first_due,
            "subject": message.subject, "text": message.text,
        }))
    }
}
