//! What every check reads: the deploy a flow is about to create, as facts and names (never a
//! variable's value, constitution III).

use ever_one_core::{Principal, WorkspaceId};
use serde::{Deserialize, Serialize};

/// The repository or image the deploy reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFacts {
    /// The Git host's provider id (`github`, `fake`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The repository, `owner/name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The connection it is read through (`con_…`); `None` for an anonymous read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// The ref asked for (a branch, a tag, a commit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// The commit the ref pinned, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether anyone may read it; `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<bool>,
    /// An image reference instead of a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// A port the deploy wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortWant {
    /// The port the process listens on.
    pub port: u16,
    /// `tcp` or `udp`.
    #[serde(default = "tcp")]
    pub protocol: String,
    /// Published on the target's own address (a stack's `host:container` mapping), not only routed.
    #[serde(default)]
    pub published: bool,
    /// The stack service it belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

fn tcp() -> String {
    "tcp".into()
}

/// A variable the deploy needs, by name only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableWant {
    /// The variable's name.
    pub name: String,
    /// The app does not start without it.
    #[serde(default)]
    pub required: bool,
    /// A value was given, generated or referenced (the value itself never travels here).
    #[serde(default)]
    pub has_value: bool,
}

/// The names the deploy would create or reuse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Names {
    /// The project's name or slug.
    #[serde(default)]
    pub project: String,
    /// The project exists already (it is reused, not created).
    #[serde(default)]
    pub project_exists: bool,
    /// The environment's name.
    #[serde(default)]
    pub environment: String,
    /// The resource's name.
    #[serde(default)]
    pub resource: String,
    /// The database resource the deploy creates beside it (its name), when it creates one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

/// The domain the deploy binds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainWant {
    /// The person's own host name; `None` for a generated one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// The database the deploy attaches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseWant {
    /// The engine (`postgres`, `mysql`, `mongodb`, `cache`).
    #[serde(default)]
    pub engine: String,
    /// An existing database resource to use (`res_…`); `None` to create one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<String>,
}

/// What every check reads. Built with [`PreflightInput::new`], then filled field by field, so a
/// field added later is never a breaking change for a check or a caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PreflightInput {
    /// The workspace the deploy is for.
    pub workspace: WorkspaceId,
    /// Who asks (checks that look at permissions read it).
    pub principal: Principal,
    /// What is deployed: `app`, `static`, `stack`, `image`; `None` when detection found nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// How it is built (`detect`, `dockerfile`, `static`, `stack`, `image`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,
    /// The target it runs on (`tgt_…`); `None` for the workspace's default placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The repository or image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceFacts>,
    /// The ports it wants.
    #[serde(default)]
    pub ports: Vec<PortWant>,
    /// The variables it needs, by name.
    #[serde(default)]
    pub variables: Vec<VariableWant>,
    /// The names it creates or reuses.
    #[serde(default)]
    pub names: Names,
    /// The domain it binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<DomainWant>,
    /// The database it attaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<DatabaseWant>,
    /// The actions the deploy would run (`projects.create`, `resources.create`, …): a check of
    /// permissions reads them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    /// Permission tokens the deploy needs beyond its actions' (`deployments:create` for the first
    /// deploy, which goes through the pipeline's slot, not an action).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
}

impl PreflightInput {
    /// An input for `workspace` asked by `principal`, with nothing else known yet.
    #[must_use]
    pub fn new(workspace: WorkspaceId, principal: Principal) -> Self {
        Self {
            workspace,
            principal,
            kind: None,
            builder: None,
            target: None,
            source: None,
            ports: Vec::new(),
            variables: Vec::new(),
            names: Names::default(),
            domain: None,
            database: None,
            actions: Vec::new(),
            permissions: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::{Principal, WorkspaceId};

    use super::{PreflightInput, VariableWant};

    #[test]
    fn an_input_reads_back_with_defaults_for_what_it_leaves_out() {
        let ws = WorkspaceId::new();
        let mut input = PreflightInput::new(ws, Principal::Anonymous);
        input.variables.push(VariableWant {
            name: "DATABASE_URL".into(),
            required: true,
            has_value: false,
        });
        let wire = serde_json::to_value(&input).unwrap();
        let back: PreflightInput = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(back, input);
        // Only names travel: a variable carries no value field.
        assert!(wire["variables"][0].get("value").is_none(), "{wire}");
        // A minimal document (an older caller) still reads.
        let minimal = serde_json::json!({
            "workspace": ws.to_string(),
            "principal": { "kind": "anonymous" },
            "ports": [{ "port": 3000 }],
        });
        let read: PreflightInput = serde_json::from_value(minimal).unwrap();
        assert_eq!(read.ports[0].protocol, "tcp");
        assert!(read.names.project.is_empty());
    }
}
