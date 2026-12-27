//! Where a hosting object sits, for scoped permission checks (spec 044 / H23 decisions 1–4).
//!
//! Scopes nest `workspace ⊃ project ⊃ environment ⊃ resource`; a binding may also name a compute
//! `target`. A hosting check names the permission token and the object's [`AccessScope`]; the
//! workspace-level checks (teams, billing, sign-in) stay [`crate::Authorizer::authorize`].

use std::collections::BTreeMap;

/// The verbs a hosting plugin's tokens use (decision 4), each granted from one access level.
pub const HOSTING_VERBS: [&str; 12] = [
    "read", "deploy", "run", "approve", "create", "write", "attach", "use", "exec", "delete",
    "manage", "install",
];

/// The access levels, least to most (decision 4). A plugin's extra verb names one of these.
pub const LEVELS: [&str; 6] = [
    "view",
    "view-sensitive",
    "deploy",
    "write",
    "delete",
    "admin",
];

/// The object a hosting check is about. Every field is optional: a check about a project fills the
/// project's fields only, one about a resource fills all it knows. Conditions on a field the scope
/// does not carry never match (they fail closed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessScope {
    /// The project's id (`prj_…`).
    pub project: Option<String>,
    /// The project's slug, for messages ("on environment `production` of `shop`").
    pub project_slug: Option<String>,
    /// The environment's id (`env_…`).
    pub environment: Option<String>,
    /// The resource's id (`res_…`).
    pub resource: Option<String>,
    /// A compute target's id (a server, pool or cluster; scope kind `target`).
    pub target: Option<String>,
    /// The resource's kind (`app`, `database`, …).
    pub kind: Option<String>,
    /// The object's own labels: the resource's, else the environment's, else the project's.
    pub labels: BTreeMap<String, String>,
    /// The project's labels (`project.labels.<key>` in a condition).
    pub project_labels: BTreeMap<String, String>,
    /// The environment's kind (`production`, `preview`, `development`, `custom`).
    pub env_kind: Option<String>,
    /// The environment's name.
    pub env_name: Option<String>,
    /// Whether the environment is protected.
    pub env_protected: Option<bool>,
}

impl AccessScope {
    /// A scope naming one project.
    #[must_use]
    pub fn project(id: impl Into<String>) -> Self {
        Self {
            project: Some(id.into()),
            ..Self::default()
        }
    }

    /// The scope in words, for a refusal: "environment `production` of `shop`".
    #[must_use]
    pub fn describe(&self) -> String {
        let project = self
            .project_slug
            .as_deref()
            .or(self.project.as_deref())
            .map(|p| format!(" of `{p}`"))
            .unwrap_or_default();
        if let Some(resource) = &self.resource {
            let env = self
                .env_name
                .as_deref()
                .map(|e| format!(" in `{e}`"))
                .unwrap_or_default();
            return format!("resource `{resource}`{env}{project}");
        }
        if let Some(env) = self.env_name.as_deref().or(self.environment.as_deref()) {
            return format!("environment `{env}`{project}");
        }
        if let Some(target) = &self.target {
            return format!("target `{target}`");
        }
        match self.project_slug.as_deref().or(self.project.as_deref()) {
            Some(p) => format!("project `{p}`"),
            None => "the workspace".to_owned(),
        }
    }
}

/// The verb of a permission token (`resources:deploy` → `deploy`).
#[must_use]
pub fn verb_of(token: &str) -> &str {
    token.rsplit_once(':').map_or("", |(_, verb)| verb)
}

#[cfg(test)]
mod tests {
    use super::{AccessScope, verb_of};

    #[test]
    fn a_scope_says_where_it_is() {
        let mut scope = AccessScope::project("prj_1");
        assert_eq!(scope.describe(), "project `prj_1`");
        scope.project_slug = Some("shop".into());
        scope.environment = Some("env_1".into());
        scope.env_name = Some("production".into());
        assert_eq!(scope.describe(), "environment `production` of `shop`");
        scope.resource = Some("res_1".into());
        assert_eq!(
            scope.describe(),
            "resource `res_1` in `production` of `shop`"
        );
        assert_eq!(AccessScope::default().describe(), "the workspace");
        assert_eq!(verb_of("resources:deploy"), "deploy");
        assert_eq!(verb_of("nonsense"), "");
    }
}
