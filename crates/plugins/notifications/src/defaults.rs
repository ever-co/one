//! A team's default channels and rules (spec 038 / H17 decision 15), made once per team the
//! first time a notice is routed for it, all editable:
//!
//! - (a) production, warning and up: in-app to members with access, email to admins and owners;
//! - (b) critical anywhere: in-app to members with access;
//! - (c) `deployment.*`: in-app to whoever deployed;
//! - (d) `billing`: in-app and email to holders of `billing:manage`;
//! - (e) `security`, warning and up: in-app and email to admins and owners;
//! - (f) `program.needs_human`: in-app to the program's owner.
//!
//! The team events (`member.*`, `team.transferred`) keep reaching the inbox as they always have
//! (decision 10's `team` row), so they have no default rule here.

use ever_one_core::OneError;
use ever_one_db::PgConnection;
use serde_json::{Value, json};

use crate::upstream;

/// The default channels: `(key, kind, name, recipients)`.
const CHANNELS: [(&str, &str, &str, &str); 6] = [
    (
        "members",
        "in_app",
        "Members with access",
        r#"{"members_with_access": true}"#,
    ),
    (
        "admins_mail",
        "email",
        "Admins and owners by email",
        r#"{"roles": ["owner", "admin"]}"#,
    ),
    (
        "admins",
        "in_app",
        "Admins and owners",
        r#"{"roles": ["owner", "admin"]}"#,
    ),
    ("actor", "in_app", "Whoever did it", r#"{"actor": true}"#),
    (
        "billing",
        "in_app",
        "Billing managers",
        r#"{"permission": "billing:manage"}"#,
    ),
    (
        "billing_mail",
        "email",
        "Billing managers by email",
        r#"{"permission": "billing:manage"}"#,
    ),
];

/// The default rules: `(builtin, name, scope, match, channel keys)`.
const RULES: [(&str, &str, &str, &str, &[&str]); 6] = [
    (
        "production",
        "Production, warning and up",
        r#"{"environments": ["production"]}"#,
        r#"{"min_severity": "warning"}"#,
        &["members", "admins_mail"],
    ),
    (
        "critical",
        "Critical anywhere",
        "{}",
        r#"{"min_severity": "critical"}"#,
        &["members"],
    ),
    (
        "deployments",
        "My deployments",
        "{}",
        r#"{"events": ["deployment.*"]}"#,
        &["actor"],
    ),
    (
        "billing",
        "Billing",
        "{}",
        r#"{"categories": ["billing"]}"#,
        &["billing", "billing_mail"],
    ),
    (
        "security",
        "Security, warning and up",
        "{}",
        r#"{"categories": ["security"], "min_severity": "warning"}"#,
        &["admins", "admins_mail"],
    ),
    (
        "needs_human",
        "Programs that need a person",
        "{}",
        r#"{"events": ["program.needs_human"]}"#,
        &["actor"],
    ),
];

fn id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new().to_string().to_lowercase())
}

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

/// Makes the default channels and rules of each of `teams` (workspace ids) that has none yet,
/// once: one statement for the teams that have them.
///
/// # Errors
/// Storage failures.
pub(crate) async fn ensure_all(tx: &mut PgConnection, teams: &[String]) -> Result<(), OneError> {
    if teams.is_empty() {
        return Ok(());
    }
    let first: Vec<String> = sqlx::query_scalar(
        "INSERT INTO p_notifications.defaults_created (workspace_id)
         SELECT unnest($1::text[]) ORDER BY 1
         ON CONFLICT (workspace_id) DO NOTHING
         RETURNING workspace_id",
    )
    .bind(teams)
    .fetch_all(&mut *tx)
    .await
    .map_err(upstream)?;
    for workspace in first {
        create(tx, &workspace).await?;
    }
    Ok(())
}

/// The default channels and rules of a team that has none yet.
async fn create(tx: &mut PgConnection, workspace: &str) -> Result<(), OneError> {
    let mut ids = std::collections::BTreeMap::new();
    for (key, kind, name, recipients) in CHANNELS {
        let channel = id("nch");
        sqlx::query(
            "INSERT INTO p_notifications.channels (id, workspace_id, kind, name, config, created_by)
             VALUES ($1, $2, $3, $4, $5, 'system')",
        )
        .bind(&channel)
        .bind(workspace)
        .bind(kind)
        .bind(name)
        .bind(json!({ "recipients": parsed(recipients) }))
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        ids.insert(key, channel);
    }
    for (builtin, name, scope, matching, keys) in RULES {
        let channels: Vec<String> = keys.iter().filter_map(|k| ids.get(k).cloned()).collect();
        sqlx::query(
            "INSERT INTO p_notifications.rules
                 (id, workspace_id, name, scope, match, channel_ids, builtin, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'system')
             ON CONFLICT (workspace_id, builtin) WHERE builtin IS NOT NULL DO NOTHING",
        )
        .bind(id("nrl"))
        .bind(workspace)
        .bind(name)
        .bind(parsed(scope))
        .bind(parsed(matching))
        .bind(&channels)
        .bind(builtin)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CHANNELS, RULES, parsed};

    #[test]
    fn every_default_is_well_formed() {
        for (_, kind, _, recipients) in CHANNELS {
            assert!(["in_app", "email"].contains(&kind));
            assert!(parsed(recipients).is_object(), "{recipients}");
        }
        let keys: Vec<&str> = CHANNELS.iter().map(|(k, ..)| *k).collect();
        for (builtin, _, scope, matching, channels) in RULES {
            assert!(
                parsed(scope).is_object() && parsed(matching).is_object(),
                "{builtin}"
            );
            assert!(channels.iter().all(|c| keys.contains(c)), "{builtin}");
        }
    }
}
