//! Groups (spec 044 / H23 decision 8): team-level sets of members that role bindings name.
//!
//! Groups are flat (a group never holds a group) and a workspace has at most
//! [`MAX_PER_WORKSPACE`]. A place in a group comes from a person (`manual`) or from the team's
//! single sign-on group claim (`sso`): at each SSO sign-in, [`sync_sso`] replaces the account's
//! `sso` places by the groups whose `sso_group` the claim names, and leaves `manual` ones alone.
//! The places are what [`crate::bindings::load`] reads through to the group's bindings.

use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

use crate::bindings::GROUP;

/// At most this many groups in a workspace (decision 8).
pub const MAX_PER_WORKSPACE: i64 = 200;

/// The longest identity-provider group a group may map (`sso_group`), and claim value read.
pub const SSO_GROUP_MAX: usize = 256;

/// At most this many values of a group claim are read at a sign-in.
pub const CLAIM_VALUES_MAX: usize = 1000;

/// One group as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Group {
    /// `grp_…`.
    pub id: String,
    /// `^[a-z][a-z0-9-]{0,40}$`, unique in the workspace.
    pub name: String,
    /// What the group is for.
    pub description: Option<String>,
    /// The identity provider's group whose members join this one at sign-in.
    pub sso_group: Option<String>,
    /// How many accounts are in it (by any source).
    pub member_count: i64,
    /// Who made it.
    pub created_by: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// One account in a group, with where its places come from (`manual`, `sso` or both).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    /// The account.
    pub account_id: String,
    /// `manual`, `sso`, or both.
    pub sources: Vec<String>,
}

/// What a group's fields may be changed to; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    /// A new name.
    pub name: Option<String>,
    /// A new description, or none.
    pub description: Option<Option<String>>,
    /// A new identity-provider group to map, or none.
    pub sso_group: Option<Option<String>>,
}

/// What a sign-in changed: the groups the account joined and left (`sso` places only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Synced {
    /// Groups gained.
    pub added: Vec<String>,
    /// Groups lost.
    pub removed: Vec<String>,
}

impl Synced {
    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// Whether `name` is a group name: a lowercase letter, then up to 40 lowercase letters, digits
/// and dashes (the table's CHECK).
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 41
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Whether `value` may be an `sso_group` or a read claim value: 1 to [`SSO_GROUP_MAX`]
/// characters, none of them control characters.
#[must_use]
pub fn valid_sso_group(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= SSO_GROUP_MAX
        && !value.chars().any(char::is_control)
}

/// The values of a group claim: a list of strings or one string. Values that are not strings or
/// that [`valid_sso_group`] refuses are skipped; at most [`CLAIM_VALUES_MAX`] are kept.
#[must_use]
pub fn claim_values(claim: Option<&serde_json::Value>) -> Vec<String> {
    let mut values: Vec<String> = match claim {
        Some(serde_json::Value::String(one)) => vec![one.clone()],
        Some(serde_json::Value::Array(many)) => many
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    values.retain(|v| valid_sso_group(v));
    values.truncate(CLAIM_VALUES_MAX);
    values.sort();
    values.dedup();
    values
}

const COLUMNS: &str = "g.id, g.name, g.description, g.sso_group, g.created_by, g.created_at,
    (SELECT count(DISTINCT m.account_id) FROM one_group_members m WHERE m.group_id = g.id)
        AS member_count";

fn row(r: &sqlx::postgres::PgRow) -> Result<Group, sqlx::Error> {
    Ok(Group {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        description: r.try_get("description")?,
        sso_group: r.try_get("sso_group")?,
        member_count: r.try_get("member_count")?,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
    })
}

/// The workspace's groups, by name.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
) -> Result<Vec<Group>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM one_groups g WHERE g.workspace_id = $1 ORDER BY g.name"
    )))
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row).collect()
}

/// One group of the workspace, by id or name.
///
/// # Errors
/// Storage failures.
pub async fn get(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id_or_name: &str,
) -> Result<Option<Group>, sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM one_groups g
          WHERE g.workspace_id = $1 AND (g.id = $2 OR g.name = $2)"
    )))
    .bind(workspace.to_string())
    .bind(id_or_name)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Creates a group; `None` when the workspace already has [`MAX_PER_WORKSPACE`]. A name taken
/// in the workspace is a unique violation (`23505`).
///
/// # Errors
/// Storage failures.
pub async fn create(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    name: &str,
    description: Option<&str>,
    sso_group: Option<&str>,
    created_by: &str,
) -> Result<Option<String>, sqlx::Error> {
    let id = format!("{GROUP}_{}", ulid::Ulid::new().to_string().to_lowercase());
    // Two creates in one workspace queue here (until the caller's transaction ends), so they
    // cannot both pass the count.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("one_groups:{workspace}"))
        .execute(&mut *conn)
        .await?;
    let done = sqlx::query(
        "INSERT INTO one_groups (id, workspace_id, name, description, sso_group, created_by)
         SELECT $1, $2, $3, $4, $5, $6
          WHERE (SELECT count(*) FROM one_groups WHERE workspace_id = $2) < $7",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(name)
    .bind(description)
    .bind(sso_group)
    .bind(created_by)
    .bind(MAX_PER_WORKSPACE)
    .execute(&mut *conn)
    .await?;
    Ok((done.rows_affected() == 1).then_some(id))
}

/// Changes a group's fields; whether it exists. A name taken is a unique violation.
///
/// # Errors
/// Storage failures.
pub async fn update(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id: &str,
    changes: &Changes,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE one_groups SET
                name = COALESCE($3, name),
                description = CASE WHEN $4 THEN $5 ELSE description END,
                sso_group = CASE WHEN $6 THEN $7 ELSE sso_group END
          WHERE workspace_id = $1 AND id = $2",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(changes.name.as_deref())
    .bind(changes.description.is_some())
    .bind(changes.description.clone().flatten())
    .bind(changes.sso_group.is_some())
    .bind(changes.sso_group.clone().flatten())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Deletes a group, its places and the role bindings that name it; how many bindings went, or
/// `None` when there is no such group.
///
/// # Errors
/// Storage failures.
pub async fn delete(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id: &str,
) -> Result<Option<u64>, sqlx::Error> {
    let bindings = sqlx::query(
        "DELETE FROM one_role_bindings
          WHERE workspace_id = $1 AND subject_kind = 'group' AND subject_id = $2",
    )
    .bind(workspace.to_string())
    .bind(id)
    .execute(&mut *conn)
    .await?;
    let group = sqlx::query("DELETE FROM one_groups WHERE workspace_id = $1 AND id = $2")
        .bind(workspace.to_string())
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok((group.rows_affected() == 1).then_some(bindings.rows_affected()))
}

/// A group's members, by account id.
///
/// # Errors
/// Storage failures.
pub async fn members(conn: &mut PgConnection, group: &str) -> Result<Vec<Member>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT account_id, array_agg(source ORDER BY source) AS sources
           FROM one_group_members
          WHERE group_id = $1
          GROUP BY account_id
          ORDER BY account_id",
    )
    .bind(group)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(Member {
                account_id: r.try_get("account_id")?,
                sources: r.try_get("sources")?,
            })
        })
        .collect()
}

/// Gives `account` a `source` place in `group`; whether it is new.
///
/// # Errors
/// Storage failures.
pub async fn add(
    conn: &mut PgConnection,
    group: &str,
    account: &str,
    source: &str,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "INSERT INTO one_group_members (group_id, account_id, source) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(group)
    .bind(account)
    .bind(source)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Takes `account` out of `group`, every place it has there; the sources it had.
///
/// # Errors
/// Storage failures.
pub async fn remove(
    conn: &mut PgConnection,
    group: &str,
    account: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let mut sources: Vec<String> = sqlx::query_scalar(
        "DELETE FROM one_group_members WHERE group_id = $1 AND account_id = $2 RETURNING source",
    )
    .bind(group)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    sources.sort();
    Ok(sources)
}

/// Replaces `account`'s `sso` places in the workspace's groups by the groups whose `sso_group`
/// is among `claimed` (decision 8); `manual` places are untouched.
///
/// # Errors
/// Storage failures.
pub async fn sync_sso(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    account: &str,
    claimed: &[String],
) -> Result<Synced, sqlx::Error> {
    let mut removed: Vec<String> = sqlx::query_scalar(
        "DELETE FROM one_group_members m USING one_groups g
          WHERE m.group_id = g.id AND g.workspace_id = $1 AND m.account_id = $2
            AND m.source = 'sso' AND NOT (g.sso_group IS NOT NULL AND g.sso_group = ANY($3))
         RETURNING m.group_id",
    )
    .bind(workspace.to_string())
    .bind(account)
    .bind(claimed)
    .fetch_all(&mut *conn)
    .await?;
    let mut added: Vec<String> = sqlx::query_scalar(
        "INSERT INTO one_group_members (group_id, account_id, source)
         SELECT g.id, $2, 'sso' FROM one_groups g
          WHERE g.workspace_id = $1 AND g.sso_group = ANY($3)
         ON CONFLICT DO NOTHING
         RETURNING group_id",
    )
    .bind(workspace.to_string())
    .bind(account)
    .bind(claimed)
    .fetch_all(&mut *conn)
    .await?;
    removed.sort();
    added.sort();
    Ok(Synced { added, removed })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{claim_values, valid_name, valid_sso_group};

    #[test]
    fn names_follow_the_table_check() {
        for ok in [
            "leads",
            "a",
            "eng-payments",
            "x9",
            &format!("a{}", "b".repeat(40)),
        ] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "Leads",
            "9lives",
            "-x",
            "a_b",
            "a b",
            &format!("a{}", "b".repeat(41)),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn claim_values_are_strings_deduplicated_and_bounded() {
        assert_eq!(claim_values(None), Vec::<String>::new());
        assert_eq!(claim_values(Some(&json!("eng"))), vec!["eng"]);
        assert_eq!(
            claim_values(Some(&json!(["ops", "eng", 7, null, "eng", "", "a\u{7}b"]))),
            vec!["eng", "ops"]
        );
        assert_eq!(
            claim_values(Some(&json!({ "eng": true }))),
            Vec::<String>::new()
        );
        let many: Vec<String> = (0..1500).map(|i| format!("g{i:04}")).collect();
        assert_eq!(
            claim_values(Some(&json!(many))).len(),
            super::CLAIM_VALUES_MAX
        );
        assert!(valid_sso_group(&"x".repeat(super::SSO_GROUP_MAX)));
        assert!(!valid_sso_group(&"x".repeat(super::SSO_GROUP_MAX + 1)));
    }
}
