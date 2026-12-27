//! Role bindings and their evaluation (spec 044 / H23 decisions 1, 2, 5, 9, 10).
//!
//! A **binding** grants a preset, a level or a workspace custom role to an account or a group,
//! inside one scope (the workspace, a project, an environment, a resource or a compute target),
//! optionally under a [`Condition`]. Rights are additive: what an account may do on an object is
//! its workspace role's grant together with every binding of the account, or of a group it
//! belongs to, whose scope contains the object and whose condition holds; an API key's scopes then
//! narrow it. There are no deny rules.
//!
//! The evaluation is pure ([`decide`], [`reach`]) so it can be tested against an independent
//! model; [`load`] reads one account's bindings in one query.

use std::collections::BTreeSet;

use ever_one_core::AccessScope;
use ever_one_core::access::verb_of;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};

use crate::conditions::{Columns, Condition, Sql, SqlValue};
use crate::levels::{Level, Preset};
use crate::roles::Catalog;

/// The id prefix of bindings.
pub const BINDING: &str = "rb";
/// The id prefix of groups.
pub const GROUP: &str = "grp";

/// Who a binding is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Subject {
    /// An account (a person or a service account).
    Account(String),
    /// A group of the workspace.
    Group(String),
}

/// What a binding grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// A built-in preset.
    Preset(Preset),
    /// A level.
    Level(Level),
    /// A workspace custom role: its tokens, granted only inside the scope.
    CustomRole {
        /// The role's name.
        name: String,
        /// Its tokens (as loaded; a deleted role grants nothing).
        tokens: BTreeSet<String>,
    },
}

impl Grant {
    /// Whether this grants `token` (of `level`) on an object at `scope`.
    #[must_use]
    pub fn allows(&self, token: &str, level: Level, scope: &AccessScope) -> bool {
        match self {
            Self::Preset(preset) => preset.allows(level, verb_of(token), scope),
            Self::Level(max) => level <= *max,
            Self::CustomRole { tokens, .. } => tokens.contains(token),
        }
    }

    /// Whether this grants anything beyond reads (spec 013 builders).
    #[must_use]
    pub fn builds(&self, catalog: &Catalog) -> bool {
        match self {
            Self::Preset(preset) => preset.builds(),
            Self::Level(level) => *level > Level::ViewSensitive,
            Self::CustomRole { tokens, .. } => tokens
                .iter()
                .any(|t| catalog.level_of(t).is_some() && verb_of(t) != "read"),
        }
    }

    /// The grant's kind and name, as stored.
    #[must_use]
    pub fn stored(&self) -> (&'static str, &str) {
        match self {
            Self::Preset(p) => ("preset", p.as_str()),
            Self::Level(l) => ("level", l.as_str()),
            Self::CustomRole { name, .. } => ("custom_role", name),
        }
    }
}

/// Where a binding applies. An environment or resource carries its ancestors' ids, so a holder
/// can see the project (and environment) their binding is inside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRef {
    /// The whole workspace.
    Workspace,
    /// One project.
    Project(String),
    /// One environment.
    Environment {
        /// The environment.
        id: String,
        /// Its project.
        project: String,
    },
    /// One resource.
    Resource {
        /// The resource.
        id: String,
        /// Its environment.
        environment: String,
        /// Its project.
        project: String,
    },
    /// One compute target (a server, pool or cluster).
    Target(String),
}

impl ScopeRef {
    /// Whether the object at `scope` is inside (or is) this scope.
    #[must_use]
    pub fn contains(&self, scope: &AccessScope) -> bool {
        let is = |want: &String, have: &Option<String>| have.as_ref() == Some(want);
        match self {
            Self::Workspace => true,
            Self::Project(id) => is(id, &scope.project),
            Self::Environment { id, .. } => is(id, &scope.environment),
            Self::Resource { id, .. } => is(id, &scope.resource),
            Self::Target(id) => is(id, &scope.target),
        }
    }

    /// Whether this scope is strictly inside the object at `scope` (a binding on an environment is
    /// inside its project). Seeing that object is what the binding's holder needs to reach it.
    #[must_use]
    pub fn is_inside(&self, scope: &AccessScope) -> bool {
        let is = |want: &String, have: &Option<String>| have.as_ref() == Some(want);
        let a_project =
            scope.environment.is_none() && scope.resource.is_none() && scope.target.is_none();
        let an_environment = scope.resource.is_none() && scope.target.is_none();
        match self {
            Self::Environment { project, .. } => a_project && is(project, &scope.project),
            Self::Resource {
                environment,
                project,
                ..
            } => {
                (a_project && is(project, &scope.project))
                    || (an_environment && is(environment, &scope.environment))
            }
            Self::Workspace | Self::Project(_) | Self::Target(_) => false,
        }
    }

    /// The object this scope names, as an access scope (its own id and its ancestors').
    #[must_use]
    pub fn as_access_scope(&self) -> AccessScope {
        match self {
            Self::Workspace => AccessScope::default(),
            Self::Project(id) => AccessScope {
                project: Some(id.clone()),
                ..AccessScope::default()
            },
            Self::Environment { id, project } => AccessScope {
                project: Some(project.clone()),
                environment: Some(id.clone()),
                ..AccessScope::default()
            },
            Self::Resource {
                id,
                environment,
                project,
            } => AccessScope {
                project: Some(project.clone()),
                environment: Some(environment.clone()),
                resource: Some(id.clone()),
                ..AccessScope::default()
            },
            Self::Target(id) => AccessScope {
                target: Some(id.clone()),
                ..AccessScope::default()
            },
        }
    }

    /// A key's `restrict` entry (spec 044 / H23 decision 15): `{"project": id}`,
    /// `{"environment": id, "project": id}`, `{"resource": id, "environment": id, "project": id}`
    /// or `{"target": id}`. `None` for anything else.
    #[must_use]
    pub fn from_restrict(entry: &serde_json::Value) -> Option<Self> {
        let get = |k: &str| {
            entry
                .get(k)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        match (
            get("resource"),
            get("environment"),
            get("project"),
            get("target"),
        ) {
            (Some(id), Some(environment), Some(project), None) => Some(Self::Resource {
                id,
                environment,
                project,
            }),
            (None, Some(id), Some(project), None) => Some(Self::Environment { id, project }),
            (None, None, Some(id), None) => Some(Self::Project(id)),
            (None, None, None, Some(id)) => Some(Self::Target(id)),
            _ => None,
        }
    }

    /// The scope's kind and id, as stored.
    #[must_use]
    pub fn stored(&self) -> (&'static str, Option<&str>) {
        match self {
            Self::Workspace => ("workspace", None),
            Self::Project(id) => ("project", Some(id)),
            Self::Environment { id, .. } => ("environment", Some(id)),
            Self::Resource { id, .. } => ("resource", Some(id)),
            Self::Target(id) => ("target", Some(id)),
        }
    }
}

/// One binding, as the evaluator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    /// `rb_…`.
    pub id: String,
    /// Who holds it.
    pub subject: Subject,
    /// What it grants.
    pub grant: Grant,
    /// Where.
    pub scope: ScopeRef,
    /// Under what condition.
    pub condition: Option<Condition>,
}

impl Binding {
    /// Whether the binding grants `token` (of `level`) on the object at `scope`: inside its scope
    /// and condition by its grant, and a non-sensitive read of the object its scope is inside.
    #[must_use]
    pub fn grants(&self, token: &str, level: Level, scope: &AccessScope) -> bool {
        if self.scope.contains(scope) {
            return self.condition.as_ref().is_none_or(|c| c.matches(scope))
                && self.grant.allows(token, level, scope);
        }
        level == Level::View && self.scope.is_inside(scope)
    }
}

/// Everything a decision is made from, loaded once per request.
#[derive(Debug, Clone, Copy)]
pub struct Holder<'a> {
    /// What the workspace role grants (`permissions_of`).
    pub role: &'a BTreeSet<String>,
    /// The account's bindings and its groups'.
    pub bindings: &'a [Binding],
    /// An API key's scopes (empty: not a key, or an unscoped one).
    pub key_scopes: &'a [String],
}

/// A scoped check's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Allowed.
    Allow,
    /// The object is visible but the permission is missing; the reason names it.
    Forbidden(String),
    /// The object is outside everything the principal can read.
    NotFound,
}

/// Decides `permission` on the object at `scope` (decisions 2 and 10).
#[must_use]
pub fn decide(
    catalog: &Catalog,
    holder: &Holder<'_>,
    permission: &str,
    scope: &AccessScope,
) -> Decision {
    let level = catalog.level_of(permission);
    let granted = holder.role.contains(permission)
        || level.is_some_and(|level| {
            holder
                .bindings
                .iter()
                .any(|b| b.grants(permission, level, scope))
        });
    if granted {
        if !holder.key_scopes.is_empty() && !holder.key_scopes.iter().any(|s| s == permission) {
            return Decision::Forbidden(format!("this API key is not scoped for `{permission}`"));
        }
        return Decision::Allow;
    }
    if !readable(catalog, holder, permission, scope) {
        return Decision::NotFound;
    }
    Decision::Forbidden(if level.is_some() {
        format!("needs `{permission}` on {}", scope.describe())
    } else {
        format!("your role does not include `{permission}`")
    })
}

/// What gives a permission on an object, as `access.check` names it (decision 28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantedBy<'a> {
    /// The workspace role.
    Role,
    /// This binding (the account's own or a group's).
    Binding(&'a Binding),
}

/// Which grant gives `permission` on the object at `scope`: the workspace role, else the first of
/// `bindings` that does. `Some` exactly where [`decide`] allows a holder without key scopes: this
/// explains an account, not a key.
#[must_use]
pub fn granted_by<'a>(
    catalog: &Catalog,
    role: &BTreeSet<String>,
    bindings: &'a [Binding],
    permission: &str,
    scope: &AccessScope,
) -> Option<GrantedBy<'a>> {
    if role.contains(permission) {
        return Some(GrantedBy::Role);
    }
    let level = catalog.level_of(permission)?;
    bindings
        .iter()
        .find(|b| b.grants(permission, level, scope))
        .map(GrantedBy::Binding)
}

/// Whether the object at `scope` is one the principal can see (decision 10): its workspace role
/// holds a token of `permission`'s plugin (the base roles do, so their members keep 403), or a
/// binding grants it a read on the object.
fn readable(catalog: &Catalog, holder: &Holder<'_>, permission: &str, scope: &AccessScope) -> bool {
    let prefix = permission.split_once(':').map_or(permission, |(p, _)| p);
    holder
        .role
        .iter()
        .any(|t| t.split_once(':').is_some_and(|(p, _)| p == prefix))
        || catalog.scoped().any(|(token, level)| {
            verb_of(token) == "read"
                && holder
                    .bindings
                    .iter()
                    .any(|b| b.grants(token, level, scope))
        })
}

/// Whether `permission` is held on at least one object of the workspace (decision 9): what a
/// scoped list, or an action on one object, asks before it reads anything. Refused as [`decide`]
/// refuses (decision 10): forbidden when the workspace role holds a token of the permission's
/// plugin or a binding gives a read somewhere; otherwise not found. So it never refuses where
/// [`decide`] would allow, and where it answers not found so does [`decide`] on every object.
#[must_use]
pub fn anywhere(catalog: &Catalog, holder: &Holder<'_>, permission: &str) -> Decision {
    // The key's narrowing is applied after, as in `decide`, so its refusal names the key.
    let unkeyed = Holder {
        key_scopes: &[],
        ..*holder
    };
    // Something of the workspace is reached: all of it, or at least one scope.
    let somewhere = |token: &str| match reach(catalog, &unkeyed, token) {
        ScopeFilter::All => true,
        ScopeFilter::Only(reaches) => !reaches.is_empty(),
    };
    if somewhere(permission) {
        if !holder.key_scopes.is_empty() && !holder.key_scopes.iter().any(|s| s == permission) {
            return Decision::Forbidden(format!("this API key is not scoped for `{permission}`"));
        }
        return Decision::Allow;
    }
    let prefix = permission.split_once(':').map_or(permission, |(p, _)| p);
    let reads_there = holder
        .role
        .iter()
        .any(|t| t.split_once(':').is_some_and(|(p, _)| p == prefix))
        // A workspace-wide binding reads everything (`All`), not nothing.
        || catalog
            .scoped()
            .any(|(token, _)| verb_of(token) == "read" && somewhere(token));
    if reads_there {
        Decision::Forbidden(format!("your role does not include `{permission}`"))
    } else {
        Decision::NotFound
    }
}

/// One way an object may be reached for a permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// Objects inside `scope` for which `condition` holds; when `unprotected`, only outside
    /// protected environments.
    At {
        /// The binding's scope.
        scope: ScopeRef,
        /// Its condition.
        condition: Option<Condition>,
        /// Only where `env.protected` is not true (the developer preset's writes).
        unprotected: bool,
    },
    /// The objects a binding's scope is inside (its project; for a resource, its environment).
    Above(ScopeRef),
}

impl Reach {
    /// Whether this reach can admit anything of project `project_id`: a list of one project's
    /// objects answers not found when none can (decision 10).
    #[must_use]
    pub fn touches(&self, project_id: &str) -> bool {
        let (Self::At { scope, .. } | Self::Above(scope)) = self;
        match scope {
            ScopeRef::Workspace => true,
            ScopeRef::Project(id) => id == project_id,
            ScopeRef::Environment { project, .. } | ScopeRef::Resource { project, .. } => {
                project == project_id
            }
            ScopeRef::Target(_) => false,
        }
    }

    fn matches(&self, scope: &AccessScope) -> bool {
        match self {
            Self::At {
                scope: at,
                condition,
                unprotected,
            } => {
                at.contains(scope)
                    && condition.as_ref().is_none_or(|c| c.matches(scope))
                    && !(*unprotected && scope.env_protected == Some(true))
            }
            Self::Above(inner) => inner.is_inside(scope),
        }
    }

    fn sql(&self, columns: &Columns<'_>, sql: &mut Sql) -> String {
        let id_is = |column: Option<&str>, id: &str, sql: &mut Sql| match column {
            Some(column) => format!("{column} = {}", sql.bind(SqlValue::Text(id.to_owned()))),
            None => "FALSE".to_owned(),
        };
        match self {
            Self::At {
                scope,
                condition,
                unprotected,
            } => {
                let mut parts = vec![match scope {
                    ScopeRef::Workspace => "TRUE".to_owned(),
                    ScopeRef::Project(id) => id_is(Some(columns.project), id, sql),
                    ScopeRef::Environment { id, .. } => id_is(columns.environment, id, sql),
                    ScopeRef::Resource { id, .. } => id_is(columns.resource, id, sql),
                    ScopeRef::Target(id) => id_is(columns.target, id, sql),
                }];
                if let Some(condition) = condition {
                    parts.push(condition.sql(columns, sql));
                }
                if *unprotected && let Some(column) = columns.env_protected {
                    parts.push(format!("{column} IS DISTINCT FROM TRUE"));
                }
                format!("({})", parts.join(" AND "))
            }
            Self::Above(inner) => {
                // Rows are projects when they have no environment column, environments when they
                // have one but no resource column.
                let projects = columns.environment.is_none()
                    && columns.resource.is_none()
                    && columns.target.is_none();
                let environments = columns.environment.is_some()
                    && columns.resource.is_none()
                    && columns.target.is_none();
                match inner {
                    ScopeRef::Environment { project, .. } if projects => {
                        id_is(Some(columns.project), project, sql)
                    }
                    ScopeRef::Resource { project, .. } if projects => {
                        id_is(Some(columns.project), project, sql)
                    }
                    ScopeRef::Resource { environment, .. } if environments => {
                        id_is(columns.environment, environment, sql)
                    }
                    _ => "FALSE".to_owned(),
                }
            }
        }
    }
}

/// Which objects a list may show (decision 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeFilter {
    /// Every object of the workspace.
    All,
    /// The objects any of these reach (none: nothing).
    Only(Vec<Reach>),
}

impl ScopeFilter {
    /// Whether the object at `scope` passes.
    #[must_use]
    pub fn matches(&self, scope: &AccessScope) -> bool {
        match self {
            Self::All => true,
            Self::Only(reaches) => reaches.iter().any(|r| r.matches(scope)),
        }
    }

    /// The filter as a SQL boolean over a list's `columns`, placeholders from `$first`. Bind the
    /// returned values in order after the query's own.
    #[must_use]
    pub fn sql_clause(&self, columns: &Columns<'_>, first: usize) -> (String, Vec<SqlValue>) {
        match self {
            Self::All => ("TRUE".to_owned(), Vec::new()),
            Self::Only(reaches) if reaches.is_empty() => ("FALSE".to_owned(), Vec::new()),
            Self::Only(reaches) => {
                let mut sql = Sql::new(first);
                let parts: Vec<String> = reaches.iter().map(|r| r.sql(columns, &mut sql)).collect();
                (format!("({})", parts.join(" OR ")), sql.binds)
            }
        }
    }
}

/// Which objects of the workspace `permission` reaches for this holder: exactly those on which
/// [`decide`] answers [`Decision::Allow`].
#[must_use]
pub fn reach(catalog: &Catalog, holder: &Holder<'_>, permission: &str) -> ScopeFilter {
    if !holder.key_scopes.is_empty() && !holder.key_scopes.iter().any(|s| s == permission) {
        return ScopeFilter::Only(Vec::new());
    }
    if holder.role.contains(permission) {
        return ScopeFilter::All;
    }
    let Some(level) = catalog.level_of(permission) else {
        return ScopeFilter::Only(Vec::new());
    };
    let verb = verb_of(permission);
    let mut reaches = Vec::new();
    for binding in holder.bindings {
        let unprotected = match &binding.grant {
            Grant::Preset(preset) => preset.reaches(level, verb),
            Grant::Level(max) => (level <= *max).then_some(false),
            Grant::CustomRole { tokens, .. } => tokens.contains(permission).then_some(false),
        };
        if let Some(unprotected) = unprotected {
            if binding.scope == ScopeRef::Workspace && binding.condition.is_none() && !unprotected {
                return ScopeFilter::All;
            }
            reaches.push(Reach::At {
                scope: binding.scope.clone(),
                condition: binding.condition.clone(),
                unprotected,
            });
        }
        if level == Level::View
            && matches!(
                binding.scope,
                ScopeRef::Environment { .. } | ScopeRef::Resource { .. }
            )
        {
            reaches.push(Reach::Above(binding.scope.clone()));
        }
    }
    ScopeFilter::Only(reaches)
}

// ── storage ─────────────────────────────────────────────────────────────────

/// A binding to create.
#[derive(Debug, Clone)]
pub struct NewBinding {
    /// Who.
    pub subject: Subject,
    /// What.
    pub grant: Grant,
    /// Where.
    pub scope: ScopeRef,
    /// Under what condition.
    pub condition: Option<Condition>,
    /// Until when (`None`: until removed).
    pub expires_at: Option<time::OffsetDateTime>,
    /// `manual`, `invitation` or `support`.
    pub source: &'static str,
    /// The support grant it comes from (`source: support`, decision 25).
    pub support_grant_id: Option<String>,
    /// Who made it.
    pub created_by: String,
}

fn invalid(message: impl Into<String>) -> sqlx::Error {
    sqlx::Error::Protocol(message.into())
}

/// Stores a binding; its id.
///
/// # Errors
/// An invalid condition (as [`sqlx::Error::Protocol`]); storage failures.
pub async fn create(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    binding: &NewBinding,
) -> Result<String, sqlx::Error> {
    if let Some(condition) = &binding.condition {
        condition.validate().map_err(invalid)?;
    }
    let id = format!("{BINDING}_{}", ulid::Ulid::new().to_string().to_lowercase());
    let (subject_kind, subject_id) = match &binding.subject {
        Subject::Account(id) => ("account", id.as_str()),
        Subject::Group(id) => ("group", id.as_str()),
    };
    let (grant_kind, grant_name) = binding.grant.stored();
    let (scope_kind, scope_id) = binding.scope.stored();
    let (project, environment) = match &binding.scope {
        ScopeRef::Environment { project, .. } => (Some(project.as_str()), None),
        ScopeRef::Resource {
            environment,
            project,
            ..
        } => (Some(project.as_str()), Some(environment.as_str())),
        _ => (None, None),
    };
    let condition = binding
        .condition
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| invalid(e.to_string()))?;
    sqlx::query(
        "INSERT INTO one_role_bindings (id, workspace_id, subject_kind, subject_id, grant_kind,
                grant_name, scope_kind, scope_id, scope_project_id, scope_environment_id, condition,
                source, expires_at, created_by, support_grant_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(subject_kind)
    .bind(subject_id)
    .bind(grant_kind)
    .bind(grant_name)
    .bind(scope_kind)
    .bind(scope_id)
    .bind(project)
    .bind(environment)
    .bind(condition)
    .bind(binding.source)
    .bind(binding.expires_at)
    .bind(&binding.created_by)
    .bind(&binding.support_grant_id)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// Removes a binding; whether there was one.
///
/// # Errors
/// Storage failures.
pub async fn delete(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM one_role_bindings WHERE workspace_id = $1 AND id = $2")
        .bind(workspace.to_string())
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// A binding as listed (its stored form).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Listed {
    /// `rb_…`.
    pub id: String,
    /// `{"account": id}` or `{"group": id}`.
    pub subject: serde_json::Value,
    /// `{"preset": name}`, `{"level": name}` or `{"role": name}`.
    pub grant: serde_json::Value,
    /// `{"workspace": true}`, `{"project": id}`, `{"environment": id, "project": id}`,
    /// `{"resource": id, "environment": id, "project": id}` or `{"target": id}`.
    pub scope: serde_json::Value,
    /// Its condition.
    pub condition: Option<serde_json::Value>,
    /// `manual`, `invitation` or `support`.
    pub source: String,
    /// Until when.
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<time::OffsetDateTime>,
    /// Who made it.
    pub created_by: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: time::OffsetDateTime,
}

/// The live bindings of `workspace` (not expired), optionally only those of one subject (an
/// account or group id), oldest first.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    subject: Option<&str>,
) -> Result<Vec<Listed>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, subject_kind, subject_id, grant_kind, grant_name, scope_kind, scope_id,
                scope_project_id, scope_environment_id, condition, source, expires_at,
                created_by, created_at
           FROM one_role_bindings
          WHERE workspace_id = $1 AND (expires_at IS NULL OR expires_at > now())
            AND ($2::text IS NULL OR subject_id = $2)
          ORDER BY created_at, id",
    )
    .bind(workspace.to_string())
    .bind(subject)
    .fetch_all(&mut *conn)
    .await?;
    let one = |key: String, value: String| {
        let mut map = serde_json::Map::new();
        map.insert(key, serde_json::Value::String(value));
        serde_json::Value::Object(map)
    };
    rows.iter()
        .map(|r| {
            let text = |c: &str| -> Result<String, sqlx::Error> { r.try_get(c) };
            let maybe = |c: &str| -> Result<Option<String>, sqlx::Error> { r.try_get(c) };
            let grant_kind = text("grant_kind")?;
            let grant_key = if grant_kind == "custom_role" {
                "role".to_owned()
            } else {
                grant_kind
            };
            let mut scope = serde_json::Map::new();
            match text("scope_kind")?.as_str() {
                "workspace" => {
                    scope.insert("workspace".into(), serde_json::Value::Bool(true));
                }
                kind => {
                    if let Some(id) = maybe("scope_id")? {
                        scope.insert(kind.to_owned(), id.into());
                    }
                    if let Some(env) = maybe("scope_environment_id")? {
                        scope.insert("environment".into(), env.into());
                    }
                    if let Some(project) = maybe("scope_project_id")? {
                        scope.insert("project".into(), project.into());
                    }
                }
            }
            Ok(Listed {
                id: text("id")?,
                subject: one(text("subject_kind")?, text("subject_id")?),
                grant: one(grant_key, text("grant_name")?),
                scope: serde_json::Value::Object(scope),
                condition: r.try_get("condition")?,
                source: text("source")?,
                expires_at: r.try_get("expires_at")?,
                created_by: text("created_by")?,
                created_at: r.try_get("created_at")?,
            })
        })
        .collect()
}

/// Removes everything that names `account` in `workspace`: its role bindings and its places in
/// the workspace's groups (a deleted service account, spec 044 / H23 decision 13). How many
/// bindings went.
///
/// # Errors
/// Storage failures.
pub async fn forget_account(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    account: &str,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "DELETE FROM one_role_bindings
          WHERE workspace_id = $1 AND subject_kind = 'account' AND subject_id = $2",
    )
    .bind(workspace.to_string())
    .bind(account)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM one_group_members
          WHERE account_id = $2
            AND group_id IN (SELECT id FROM one_groups WHERE workspace_id = $1)",
    )
    .bind(workspace.to_string())
    .bind(account)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Creates a group; its id.
///
/// # Errors
/// Storage failures (a name taken in the workspace among them).
pub async fn create_group(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    name: &str,
    created_by: &str,
) -> Result<String, sqlx::Error> {
    let id = format!("{GROUP}_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO one_groups (id, workspace_id, name, created_by) VALUES ($1, $2, $3, $4)",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(name)
    .bind(created_by)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// Adds an account to a group (`manual` or `sso`); nothing when it is a member already.
///
/// # Errors
/// Storage failures.
pub async fn add_member(
    conn: &mut PgConnection,
    group: &str,
    account: &str,
    source: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO one_group_members (group_id, account_id, source) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(group)
    .bind(account)
    .bind(source)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One account's unexpired bindings and its groups', as [`load`] reads them (`$1` the workspace,
/// `$2` the account): two branches that each use the subject index, so the cost follows the
/// account's bindings, not the workspace's (A-H23-13).
pub const LOAD_SQL: &str = "
    WITH held AS (
        SELECT b.* FROM one_role_bindings b
         WHERE b.workspace_id = $1 AND b.subject_kind = 'account' AND b.subject_id = $2
        UNION ALL
        SELECT b.* FROM one_role_bindings b
          JOIN one_group_members m ON m.group_id = b.subject_id AND m.account_id = $2
          JOIN one_groups g ON g.id = m.group_id AND g.workspace_id = $1
         WHERE b.workspace_id = $1 AND b.subject_kind = 'group'
    )
    SELECT DISTINCT ON (h.id) h.id, h.subject_kind, h.subject_id, h.grant_kind, h.grant_name,
           h.scope_kind, h.scope_id, h.scope_project_id, h.scope_environment_id, h.condition,
           r.permissions
      FROM held h
      LEFT JOIN one_roles r ON h.grant_kind = 'custom_role'
                           AND r.workspace_id = h.workspace_id AND r.name = h.grant_name
     WHERE h.expires_at IS NULL OR h.expires_at > now()
     ORDER BY h.id";

/// The unexpired bindings of `account` in `workspace`, its groups' included, in one query.
/// A binding to a custom role carries the role's tokens as they are now.
///
/// # Errors
/// Storage failures; a stored row the evaluator cannot read (as [`sqlx::Error::Protocol`]).
pub async fn load(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    account: &str,
) -> Result<Vec<Binding>, sqlx::Error> {
    let rows = sqlx::query(LOAD_SQL)
        .bind(workspace.to_string())
        .bind(account)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(row).collect()
}

/// Every unexpired binding of a workspace (for counting builders and for `access.check`).
///
/// # Errors
/// As [`load`].
pub async fn of_workspace(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
) -> Result<Vec<Binding>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT b.id, b.subject_kind, b.subject_id, b.grant_kind, b.grant_name, b.scope_kind,
                b.scope_id, b.scope_project_id, b.scope_environment_id, b.condition,
                r.permissions
           FROM one_role_bindings b
           LEFT JOIN one_roles r ON b.grant_kind = 'custom_role'
                                AND r.workspace_id = b.workspace_id AND r.name = b.grant_name
          WHERE b.workspace_id = $1 AND (b.expires_at IS NULL OR b.expires_at > now())
          ORDER BY b.id",
    )
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row).collect()
}

fn row(r: &sqlx::postgres::PgRow) -> Result<Binding, sqlx::Error> {
    let text = |column: &str| -> Result<String, sqlx::Error> { r.try_get(column) };
    let maybe = |column: &str| -> Result<Option<String>, sqlx::Error> { r.try_get(column) };
    let subject = match text("subject_kind")?.as_str() {
        "account" => Subject::Account(text("subject_id")?),
        "group" => Subject::Group(text("subject_id")?),
        other => return Err(invalid(format!("a binding's subject kind `{other}`"))),
    };
    let name = text("grant_name")?;
    let grant = match text("grant_kind")?.as_str() {
        "preset" => Grant::Preset(
            Preset::parse(&name).ok_or_else(|| invalid(format!("a binding's preset `{name}`")))?,
        ),
        "level" => Grant::Level(
            Level::parse(&name).ok_or_else(|| invalid(format!("a binding's level `{name}`")))?,
        ),
        "custom_role" => {
            let tokens: Option<Vec<String>> = r.try_get("permissions")?;
            Grant::CustomRole {
                name,
                tokens: tokens.unwrap_or_default().into_iter().collect(),
            }
        }
        other => return Err(invalid(format!("a binding's grant kind `{other}`"))),
    };
    let id = maybe("scope_id")?;
    let need = |v: Option<String>, what: &str| {
        v.ok_or_else(|| invalid(format!("a binding without its {what}")))
    };
    let scope = match text("scope_kind")?.as_str() {
        "workspace" => ScopeRef::Workspace,
        "project" => ScopeRef::Project(need(id, "project")?),
        "environment" => ScopeRef::Environment {
            id: need(id, "environment")?,
            project: need(maybe("scope_project_id")?, "project")?,
        },
        "resource" => ScopeRef::Resource {
            id: need(id, "resource")?,
            environment: need(maybe("scope_environment_id")?, "environment")?,
            project: need(maybe("scope_project_id")?, "project")?,
        },
        "target" => ScopeRef::Target(need(id, "target")?),
        other => return Err(invalid(format!("a binding's scope kind `{other}`"))),
    };
    let condition: Option<serde_json::Value> = r.try_get("condition")?;
    let condition = condition
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| invalid(format!("a binding's condition: {e}")))?;
    Ok(Binding {
        id: text("id")?,
        subject,
        grant,
        scope,
        condition,
    })
}

// ── a key's restriction (decision 15) ───────────────────────────────────────

/// Whether `scope` is inside one of a key's `restrict` scopes (no restriction: always).
#[must_use]
pub fn within(restrict: &[ScopeRef], scope: &AccessScope) -> bool {
    restrict.is_empty() || restrict.iter().any(|r| r.contains(scope))
}

/// `filter` narrowed to a key's `restrict` scopes: what a restricted key reaches is what its
/// holder reaches inside them. An ancestor read (`Reach::Above`) survives only where the
/// restriction holds the ancestors too.
#[must_use]
pub fn restrict_filter(filter: ScopeFilter, restrict: &[ScopeRef]) -> ScopeFilter {
    if restrict.is_empty() {
        return filter;
    }
    let reaches = match filter {
        ScopeFilter::All => restrict
            .iter()
            .map(|s| Reach::At {
                scope: s.clone(),
                condition: None,
                unprotected: false,
            })
            .collect(),
        ScopeFilter::Only(reaches) => {
            let mut out = Vec::new();
            for reach in reaches {
                for s in restrict {
                    match &reach {
                        Reach::At {
                            scope,
                            condition,
                            unprotected,
                        } => {
                            if s.contains(&scope.as_access_scope()) {
                                out.push(reach.clone());
                            } else if scope.contains(&s.as_access_scope()) {
                                out.push(Reach::At {
                                    scope: s.clone(),
                                    condition: condition.clone(),
                                    unprotected: *unprotected,
                                });
                            }
                        }
                        Reach::Above(scope) => {
                            let ancestors = match scope {
                                ScopeRef::Environment { project, .. }
                                | ScopeRef::Resource { project, .. } => {
                                    ScopeRef::Project(project.clone()).as_access_scope()
                                }
                                _ => continue,
                            };
                            if s.contains(&ancestors) {
                                out.push(reach.clone());
                            }
                        }
                    }
                }
            }
            out
        }
    };
    ScopeFilter::Only(reaches)
}
