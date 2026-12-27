//! Keyless CI federation (spec 044 / H23 decision 16): a service account's trust rules
//! `{issuer, audience, claims}`. A CI job's OIDC token from `issuer`, for `audience` (by default the
//! installation's API URL), whose claims match every claim of one rule (exactly, or as a glob
//! where `*` is any run of characters) is exchanged for a 15-minute key of the account
//! (`kind = 'federated'`). The signature and times are the caller's to check
//! ([`ever_one_crypto`]'s `jws`), as is fetching the issuer's keys.
//!
//! A rule must name the repository or project it trusts (`repository`, `project_path`, their ids
//! or their owner's), with a literal owner: a rule that every repository on the CI provider
//! matches would hand the team's rights to anyone with a CI job.

use std::collections::BTreeMap;

use ever_one_core::{AccountId, WorkspaceId};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// How long a federated key lives.
pub const FEDERATED_KEY_MINUTES: i64 = 15;

/// The most rules one service account holds.
pub const MAX_RULES: i64 = 20;

/// The most claims one rule names.
const MAX_CLAIMS: usize = 20;

/// Claims that say which repository or project a token is for (GitHub Actions and GitLab).
pub const IDENTITY_CLAIMS: [&str; 8] = [
    "repository",
    "repository_id",
    "repository_owner",
    "repository_owner_id",
    "project_path",
    "project_id",
    "namespace_path",
    "namespace_id",
];

/// A trust rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rule {
    /// Id.
    pub id: String,
    /// The token issuer, exactly as its `iss` claim says.
    pub issuer: String,
    /// The audience the token must carry; `None` = the installation's API URL.
    pub audience: Option<String>,
    /// Claim → exact value or glob.
    pub claims: BTreeMap<String, String>,
    /// Who made it.
    pub created_by: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

fn claim_name_ok(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// Checks a rule's fields (the issuer's URL shape is the caller's: it knows whether the
/// installation is a loopback one).
///
/// # Errors
/// What is wrong, for the person.
pub fn check_rule(
    issuer: &str,
    audience: Option<&str>,
    claims: &BTreeMap<String, String>,
) -> Result<(), String> {
    if issuer.is_empty() || issuer.len() > 300 || issuer.chars().any(char::is_whitespace) {
        return Err("the issuer is a URL of at most 300 characters".into());
    }
    if audience.is_some_and(|a| a.is_empty() || a.len() > 300) {
        return Err("an audience is 1 to 300 characters".into());
    }
    if claims.is_empty() || claims.len() > MAX_CLAIMS {
        return Err(format!("a rule names 1 to {MAX_CLAIMS} claims"));
    }
    if let Some((name, _)) = claims
        .iter()
        .find(|(k, v)| !claim_name_ok(k) || v.is_empty() || v.len() > 300)
    {
        return Err(format!(
            "`{name}`: a claim is a lower-case name and a value of 1 to 300 characters"
        ));
    }
    let pinned = IDENTITY_CLAIMS.iter().any(|name| {
        claims.get(*name).is_some_and(|value| {
            let owner = value.split('/').next().unwrap_or_default();
            !owner.is_empty() && !owner.contains('*')
        })
    });
    if !pinned {
        return Err(format!(
            "a rule names the repository or project it trusts, with a literal owner ({})",
            IDENTITY_CLAIMS.join(", ")
        ));
    }
    Ok(())
}

/// Whether `value` matches `pattern`, where `*` is any run of characters (`/` included) and
/// everything else is literal.
#[must_use]
pub fn glob(pattern: &str, value: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == value;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !value.starts_with(first) || value.len() < first.len() + last.len() {
        return false;
    }
    if !value.ends_with(last) {
        return false;
    }
    let mut rest = &value[first.len()..value.len() - last.len()];
    for middle in &parts[1..parts.len() - 1] {
        match rest.find(middle) {
            Some(at) => rest = &rest[at + middle.len()..],
            None => return false,
        }
    }
    true
}

/// A claim's value as text (strings as they are, numbers and booleans printed); `None` for
/// anything else.
fn claim_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

impl Rule {
    /// Whether the token's `claims` match every claim of the rule.
    #[must_use]
    pub fn matches(&self, claims: &Value) -> bool {
        self.claims.iter().all(|(name, pattern)| {
            claims
                .get(name)
                .and_then(claim_text)
                .is_some_and(|value| glob(pattern, &value))
        })
    }
}

fn rule_of(row: &sqlx::postgres::PgRow) -> DbResult<Rule> {
    let claims: Value = row.try_get("claims").map_err(DbError::sql)?;
    Ok(Rule {
        id: row.try_get("id").map_err(DbError::sql)?,
        issuer: row.try_get("issuer").map_err(DbError::sql)?,
        audience: row.try_get("audience").map_err(DbError::sql)?,
        claims: serde_json::from_value(claims).map_err(DbError::sql)?,
        created_by: row.try_get("created_by").map_err(DbError::sql)?,
        created_at: row.try_get("created_at").map_err(DbError::sql)?,
    })
}

/// Stores a rule for service account `account` of `workspace`; `None` when it already holds
/// [`MAX_RULES`]. The caller has checked it ([`check_rule`]).
///
/// # Errors
/// Storage failures.
pub async fn add_rule(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
    issuer: &str,
    audience: Option<&str>,
    claims: &BTreeMap<String, String>,
    created_by: &str,
) -> DbResult<Option<Rule>> {
    let id = format!("fr_{}", ulid::Ulid::new().to_string().to_lowercase());
    let row = sqlx::query(
        "INSERT INTO one_federation_rules
                (id, workspace_id, account_id, issuer, audience, claims, created_by)
         SELECT $1, $2, $3, $4, $5, $6, $7
          WHERE (SELECT count(*) FROM one_federation_rules WHERE account_id = $3) < $8
         RETURNING id, issuer, audience, claims, created_by, created_at",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(account.to_string())
    .bind(issuer)
    .bind(audience)
    .bind(serde_json::to_value(claims).map_err(DbError::sql)?)
    .bind(created_by)
    .bind(MAX_RULES)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.as_ref().map(rule_of).transpose()
}

/// A service account's rules, oldest first.
///
/// # Errors
/// Storage failures.
pub async fn rules_of(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<Vec<Rule>> {
    let rows = sqlx::query(
        "SELECT id, issuer, audience, claims, created_by, created_at FROM one_federation_rules
          WHERE workspace_id = $1 AND account_id = $2 ORDER BY created_at, id",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter().map(rule_of).collect()
}

/// Removes a rule; whether there was one.
///
/// # Errors
/// Storage failures.
pub async fn delete_rule(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
    id: &str,
) -> DbResult<bool> {
    let done = sqlx::query(
        "DELETE FROM one_federation_rules WHERE workspace_id = $1 AND account_id = $2 AND id = $3",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{Rule, check_rule, glob};

    fn claims(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn globs_match_runs_of_anything() {
        assert!(glob("acme/shop", "acme/shop"));
        assert!(!glob("acme/shop", "acme/shop2"));
        assert!(glob("refs/heads/*", "refs/heads/main"));
        assert!(glob("refs/heads/*", "refs/heads/feat/x"));
        assert!(!glob("refs/heads/*", "refs/tags/v1"));
        assert!(glob("acme/*-api", "acme/shop-api"));
        assert!(!glob("acme/*-api", "acme/shop-web"));
        assert!(glob("*", ""));
        assert!(glob("a*b*c", "abc"));
        assert!(!glob("a*b*c", "acb"));
        assert!(!glob("ab*ba", "aba"), "the ends do not overlap");
    }

    #[test]
    fn a_rule_pins_a_repository_with_a_literal_owner() {
        let issuer = "https://token.actions.githubusercontent.com";
        assert!(check_rule(issuer, None, &claims(&[("repository", "acme/shop")])).is_ok());
        assert!(check_rule(issuer, None, &claims(&[("repository", "acme/*")])).is_ok());
        assert!(check_rule(issuer, None, &claims(&[("project_path", "acme/web")])).is_ok());
        assert!(check_rule(issuer, None, &claims(&[("repository", "*/shop")])).is_err());
        assert!(check_rule(issuer, None, &claims(&[("repository", "*")])).is_err());
        assert!(check_rule(issuer, None, &claims(&[("ref", "refs/heads/main")])).is_err());
        assert!(check_rule(issuer, None, &claims(&[])).is_err());
        assert!(check_rule(issuer, Some(""), &claims(&[("repository", "acme/shop")])).is_err());
        assert!(check_rule(issuer, None, &claims(&[("Repo", "acme/shop")])).is_err());
    }

    #[test]
    fn a_rule_matches_every_claim_it_names() {
        let rule = Rule {
            id: "fr_1".into(),
            issuer: "https://token.actions.githubusercontent.com".into(),
            audience: None,
            claims: claims(&[("repository", "acme/shop"), ("ref", "refs/heads/*")]),
            created_by: "acc".into(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
        };
        assert!(rule.matches(&json!({ "repository": "acme/shop", "ref": "refs/heads/main" })));
        assert!(!rule.matches(&json!({ "repository": "acme/shop", "ref": "refs/tags/v1" })));
        assert!(!rule.matches(&json!({ "repository": "evil/shop", "ref": "refs/heads/main" })));
        assert!(
            !rule.matches(&json!({ "repository": "acme/shop" })),
            "a claim missing"
        );
        let ids = Rule {
            claims: claims(&[("repository_id", "42")]),
            ..rule
        };
        assert!(
            ids.matches(&json!({ "repository_id": 42 })),
            "numbers print"
        );
        assert!(!ids.matches(&json!({ "repository_id": [42] })));
    }
}
