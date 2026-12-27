//! Workspaces (teams) and memberships.

use ever_one_core::{AccountId, WorkspaceId};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// A workspace as a member sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Workspace {
    /// Id.
    pub id: WorkspaceId,
    /// URL-safe, globally unique.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// The account's personal workspace.
    pub personal: bool,
    /// The member's role.
    pub role: String,
    /// Enterprise SSO provider id, when enforced.
    pub sso_provider: Option<String>,
    /// Whether its members must hold a second factor (spec 044 decision 26a).
    pub require_second_factor: bool,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

fn parse_ws(raw: &str) -> DbResult<WorkspaceId> {
    raw.parse()
        .map_err(|e| DbError::Sql(format!("bad workspace id `{raw}`: {e}")))
}

fn parse_account(raw: &str) -> DbResult<AccountId> {
    raw.parse()
        .map_err(|e| DbError::Sql(format!("bad account id `{raw}`: {e}")))
}

fn row_to_workspace(row: &sqlx::postgres::PgRow) -> DbResult<Workspace> {
    let id: String = row.try_get("id").map_err(DbError::sql)?;
    Ok(Workspace {
        id: parse_ws(&id)?,
        slug: row.try_get("slug").map_err(DbError::sql)?,
        name: row.try_get("name").map_err(DbError::sql)?,
        personal: row.try_get("personal").map_err(DbError::sql)?,
        role: row.try_get("role").map_err(DbError::sql)?,
        sso_provider: row.try_get("sso_provider").map_err(DbError::sql)?,
        require_second_factor: row.try_get("require_second_factor").map_err(DbError::sql)?,
        created_at: row.try_get("created_at").map_err(DbError::sql)?,
    })
}

/// Turns a name into a slug candidate: lowercase ASCII, digits and single hyphens.
#[must_use]
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-').to_owned();
    let slug: String = slug.chars().take(48).collect();
    if slug.is_empty() {
        "team".to_owned()
    } else {
        slug
    }
}

/// Creates a workspace with `owner` as its first member (role `owner`). The slug is made unique
/// by appending `-2`, `-3`, … when taken.
///
/// # Errors
/// Storage failures.
pub async fn create(
    tx: &mut PgConnection,
    owner: AccountId,
    name: &str,
    personal: bool,
) -> DbResult<WorkspaceId> {
    let id = WorkspaceId::new();
    let base = slugify(name);
    let mut attempt = 1_u32;
    loop {
        let slug = if attempt == 1 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        let inserted = sqlx::query(
            "INSERT INTO one_workspaces (id, slug, name, personal, owner_account_id)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (slug) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(&slug)
        .bind(name.trim())
        .bind(personal)
        .bind(owner.to_string())
        .execute(&mut *tx)
        .await
        .map_err(DbError::sql)?;
        if inserted.rows_affected() == 1 {
            break;
        }
        attempt += 1;
        if attempt > 200 {
            return Err(DbError::Sql("could not find a free slug".into()));
        }
    }
    sqlx::query(
        "INSERT INTO one_memberships (workspace_id, account_id, role) VALUES ($1, $2, 'owner')",
    )
    .bind(id.to_string())
    .bind(owner.to_string())
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    Ok(id)
}

/// The workspaces an account belongs to (personal first, then by name).
///
/// # Errors
/// Storage failures.
pub async fn list_for(conn: &mut PgConnection, account: AccountId) -> DbResult<Vec<Workspace>> {
    let rows = sqlx::query(
        "SELECT w.id, w.slug, w.name, w.personal, w.sso_provider, w.require_second_factor,
                w.created_at, m.role
         FROM one_workspaces w JOIN one_memberships m ON m.workspace_id = w.id
         WHERE m.account_id = $1 AND w.deleted_at IS NULL
         ORDER BY w.personal DESC, lower(w.name)",
    )
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter().map(row_to_workspace).collect()
}

/// One workspace as `account` sees it, or `None` if not a member (or it does not exist).
///
/// # Errors
/// Storage failures.
pub async fn get_for(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<Option<Workspace>> {
    let row = sqlx::query(
        "SELECT w.id, w.slug, w.name, w.personal, w.sso_provider, w.require_second_factor,
                w.created_at, m.role
         FROM one_workspaces w JOIN one_memberships m ON m.workspace_id = w.id
         WHERE w.id = $1 AND m.account_id = $2 AND w.deleted_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.as_ref().map(row_to_workspace).transpose()
}

/// The account's personal workspace, if it has one.
///
/// # Errors
/// Storage failures.
pub async fn personal_of(
    conn: &mut PgConnection,
    account: AccountId,
) -> DbResult<Option<WorkspaceId>> {
    let row = sqlx::query(
        "SELECT id FROM one_workspaces WHERE owner_account_id = $1 AND personal AND deleted_at IS NULL",
    )
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| {
        let id: String = r.try_get("id").map_err(DbError::sql)?;
        parse_ws(&id)
    })
    .transpose()
}

/// Renames a workspace.
///
/// # Errors
/// Storage failures.
pub async fn rename(conn: &mut PgConnection, workspace: WorkspaceId, name: &str) -> DbResult<()> {
    sqlx::query("UPDATE one_workspaces SET name = $2 WHERE id = $1")
        .bind(workspace.to_string())
        .bind(name.trim())
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// The sign-in method a live workspace requires, if any: a login provider id, or `sso:<config>`
/// for the team's own identity provider (spec 011).
///
/// # Errors
/// Storage failures.
pub async fn sso_required(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> DbResult<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT sso_provider FROM one_workspaces WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .flatten())
}

/// What a workspace asks of the people acting in it (spec 011, spec 044 decision 26a).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignInRules {
    /// The sign-in method it requires ([`sso_required`]).
    pub sso_provider: Option<String>,
    /// Whether its members must hold a second factor.
    pub require_second_factor: bool,
}

/// A workspace's [`SignInRules`]; the defaults for a missing or deleted one.
///
/// # Errors
/// Storage failures.
pub async fn sign_in_rules(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> DbResult<SignInRules> {
    let row: Option<(Option<String>, bool)> = sqlx::query_as(
        "SELECT sso_provider, require_second_factor FROM one_workspaces
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(row.map_or_else(
        SignInRules::default,
        |(sso_provider, require_second_factor)| SignInRules {
            sso_provider,
            require_second_factor,
        },
    ))
}

/// Requires (or stops requiring) a second factor of a workspace's members.
///
/// # Errors
/// Storage failures.
pub async fn set_second_factor(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    required: bool,
) -> DbResult<()> {
    sqlx::query("UPDATE one_workspaces SET require_second_factor = $2 WHERE id = $1")
        .bind(workspace.to_string())
        .bind(required)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// Sets or clears Enterprise SSO enforcement.
///
/// # Errors
/// Storage failures.
pub async fn set_sso(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    provider: Option<&str>,
) -> DbResult<()> {
    sqlx::query("UPDATE one_workspaces SET sso_provider = $2 WHERE id = $1")
        .bind(workspace.to_string())
        .bind(provider)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// Soft-deletes a workspace. Platform rows only: no repository is touched (rule R4).
///
/// # Errors
/// Storage failures.
pub async fn delete(conn: &mut PgConnection, workspace: WorkspaceId) -> DbResult<()> {
    sqlx::query("UPDATE one_workspaces SET deleted_at = now() WHERE id = $1")
        .bind(workspace.to_string())
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// A member as listed.
#[derive(Debug, Clone, Serialize)]
pub struct Member {
    /// Account id.
    pub account_id: AccountId,
    /// Primary email.
    pub email: String,
    /// Display name.
    pub name: String,
    /// Avatar.
    pub avatar_url: Option<String>,
    /// Role name.
    pub role: String,
    /// Joined.
    #[serde(with = "time::serde::rfc3339")]
    pub joined_at: OffsetDateTime,
}

/// A workspace's members.
///
/// # Errors
/// Storage failures.
pub async fn members(conn: &mut PgConnection, workspace: WorkspaceId) -> DbResult<Vec<Member>> {
    let rows = sqlx::query(
        "SELECT m.account_id, m.role, m.created_at, a.name, a.avatar_url, e.email
         FROM one_memberships m
         JOIN one_accounts a ON a.id = m.account_id AND a.deleted_at IS NULL
         JOIN one_emails e ON e.account_id = a.id AND e.is_primary
         WHERE m.workspace_id = $1 ORDER BY m.created_at",
    )
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|row| {
            let id: String = row.try_get("account_id").map_err(DbError::sql)?;
            Ok(Member {
                account_id: parse_account(&id)?,
                email: row.try_get("email").map_err(DbError::sql)?,
                name: row.try_get("name").map_err(DbError::sql)?,
                avatar_url: row.try_get("avatar_url").map_err(DbError::sql)?,
                role: row.try_get("role").map_err(DbError::sql)?,
                joined_at: row.try_get("created_at").map_err(DbError::sql)?,
            })
        })
        .collect()
}

/// The role `account` holds in `workspace`, if a member.
///
/// # Errors
/// Storage failures.
pub async fn role_of(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<Option<String>> {
    let row = sqlx::query(
        "SELECT m.role FROM one_memberships m JOIN one_workspaces w ON w.id = m.workspace_id
         WHERE m.workspace_id = $1 AND m.account_id = $2 AND w.deleted_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| r.try_get("role").map_err(DbError::sql))
        .transpose()
}

/// The role `account` holds in `workspace` for deciding what it may do: none when the account
/// is deleted. Its memberships stay (the team still sees and removes them, through
/// [`role_of`]), but nothing acting for it (a workflow it saved, spec 082 / H61) may act through
/// them.
///
/// # Errors
/// Storage failures.
pub async fn acting_role_of(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<Option<String>> {
    let row = sqlx::query(
        "SELECT m.role FROM one_memberships m
           JOIN one_workspaces w ON w.id = m.workspace_id
           JOIN one_accounts a ON a.id = m.account_id
         WHERE m.workspace_id = $1 AND m.account_id = $2
           AND w.deleted_at IS NULL AND a.deleted_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| r.try_get("role").map_err(DbError::sql))
        .transpose()
}

/// How many owners a workspace has.
///
/// # Errors
/// Storage failures.
pub async fn owner_count(conn: &mut PgConnection, workspace: WorkspaceId) -> DbResult<i64> {
    sqlx::query(
        "SELECT count(*) AS n FROM one_memberships WHERE workspace_id = $1 AND role = 'owner'",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .try_get("n")
    .map_err(DbError::sql)
}

/// Adds (or re-roles) a member.
///
/// # Errors
/// Storage failures.
pub async fn upsert_member(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
    role: &str,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO one_memberships (workspace_id, account_id, role) VALUES ($1, $2, $3)
         ON CONFLICT (workspace_id, account_id) DO UPDATE SET role = EXCLUDED.role",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .bind(role)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// Removes a member.
///
/// # Errors
/// Storage failures.
pub async fn remove_member(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<bool> {
    let result =
        sqlx::query("DELETE FROM one_memberships WHERE workspace_id = $1 AND account_id = $2")
            .bind(workspace.to_string())
            .bind(account.to_string())
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}

/// Workspaces an account is the sole owner of (account deletion is refused while any exist,
/// except the personal one which is deleted with the account).
///
/// # Errors
/// Storage failures.
pub async fn solely_owned(conn: &mut PgConnection, account: AccountId) -> DbResult<Vec<String>> {
    let rows = sqlx::query(
        "SELECT w.name FROM one_workspaces w
         JOIN one_memberships m ON m.workspace_id = w.id AND m.account_id = $1 AND m.role = 'owner'
         WHERE w.deleted_at IS NULL AND NOT w.personal
           AND (SELECT count(*) FROM one_memberships o WHERE o.workspace_id = w.id AND o.role = 'owner') = 1",
    )
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|r| r.try_get("name").map_err(DbError::sql))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::slugify;

    #[test]
    fn slugs_are_url_safe() {
        assert_eq!(slugify("Acme Corp"), "acme-corp");
        assert_eq!(slugify("  ÀB  c!!d "), "b-c-d");
        assert_eq!(slugify("!!!"), "team");
        assert_eq!(slugify("a--b"), "a-b");
    }
}
