//! `deploy-flow.plan`, the dry run (spec 083 decision 4, plan §5): the typed operations a create
//! would run, in apply order, with the exact input each sends (`${given}` in place of a value,
//! `${project}`, `${connection}`, `${resource}` for what an earlier step makes), what is skipped
//! and why, what a flow never does, the pre-flight findings, and `plan_hash`: SHA-256 of the
//! canonical JSON of `{version, source without commit, operations}`.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::OneError;
use ever_one_plugin_api::ActionContext;
use ever_one_preflight_api::{
    DatabaseWant, DomainWant, Finding, Names, PortWant, PreflightInput, SourceFacts, VariableWant,
};
use ever_one_resources_api::model::BUILT_IN_ENVIRONMENTS;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Deps;
use crate::errors;

pub(crate) mod stack;

/// The plan document's version.
pub(crate) const VERSION: u32 = 1;

/// What a flow never does (spec 083 plan §5).
pub(crate) const NOT_DONE: &[&str] = &[
    "copy data from anywhere",
    "change DNS records",
    "delete anything that existed before this flow",
];

/// How a variable gets its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ValueSource {
    /// The person gives it at create time (sealed until the step sets it).
    Given,
    /// The platform generates it once.
    Generated,
    /// A reference to an attached resource's output.
    Reference,
    /// The app's own default (nothing is set).
    Default,
}

/// Build overrides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BuildChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) install: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start: Option<String>,
}

/// The person's choices (spec decision 5's screen), names only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Choices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// `create` (default when the app wants one), `none`, or an existing database (`res_…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) database: Option<String>,
    /// `generated` (default) or the person's own host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) domain: Option<String>,
    /// Push to deploy (default: on when a connection reads the repository).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) push: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) build: Option<BuildChoice>,
    /// Where each variable's value comes from, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) variables: BTreeMap<String, ValueSource>,
}

/// The names of the variables a plan of `detection` gives a value or a source: the detected ones
/// and the person's own (`choices.variables`). A stack's `environment` name among them is not said
/// ([`stack::mapped`]).
pub(crate) fn given_names(detection: &Value, choices: &Choices) -> BTreeSet<String> {
    detection["variables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["name"].as_str())
        .map(str::to_owned)
        .chain(choices.variables.keys().cloned())
        .collect()
}

/// Whether `name` may name a variable.
pub(crate) fn valid_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The choice properties of the plan input's schema.
pub(crate) fn choice_properties() -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "project": { "type": "string", "minLength": 1, "maxLength": 100, "description": "The project (an existing project's slug, or the name of a new one; default: the repository's name)." },
        "environment": { "type": "string", "minLength": 1, "maxLength": 31, "description": "The environment (default production)." },
        "name": { "type": "string", "minLength": 1, "maxLength": 41, "description": "The resource's name ([a-z][a-z0-9-]{0,40}; default: from the repository's name)." },
        "database": { "type": "string", "maxLength": 64, "description": "`create` (default when the app wants one), `none`, or an existing database (res_…)." },
        "domain": { "type": "string", "maxLength": 253, "description": "`generated` (default) or your own host name." },
        "push": { "type": "boolean", "description": "Deploy on every push (default: on when a connection reads the repository)." },
        "build": { "type": "object", "additionalProperties": false, "properties": {
            "install": { "type": "string", "maxLength": 1000 },
            "build": { "type": "string", "maxLength": 1000 },
            "start": { "type": "string", "maxLength": 1000 }
        } },
        "variables": { "type": "object", "maxProperties": 200, "description": "Where each variable's value comes from, by name: given (at create), generated, reference, default. Never a value.",
            "additionalProperties": { "type": "string", "enum": ["given", "generated", "reference", "default"] } }
    }) else {
        return serde_json::Map::new();
    };
    map
}

/// One planned operation.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[allow(
    clippy::struct_field_names,
    reason = "`op` is the operation's type, its name on the wire"
)]
pub(crate) struct Op {
    pub(crate) seq: u32,
    pub(crate) op: &'static str,
    pub(crate) subject: String,
    /// The action it runs; `None` for an operation that is part of another (a push trigger is
    /// the source's `auto: push`).
    pub(crate) action: Option<&'static str>,
    pub(crate) permission: Option<&'static str>,
    pub(crate) input: Value,
    pub(crate) reuse: bool,
    pub(crate) after: Vec<u32>,
}

/// Something the plan does not do, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Skip {
    pub(crate) op: &'static str,
    pub(crate) subject: String,
    pub(crate) reason: &'static str,
}

/// The names the plan uses, and what it resolved before planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlanNames {
    pub(crate) project: String,
    pub(crate) project_exists: bool,
    pub(crate) environment: String,
    pub(crate) environment_exists: bool,
    pub(crate) resource: String,
    /// The target the person chose (`tgt_…`): the placement of what the plan creates.
    pub(crate) target: Option<String>,
    /// The name of the existing database the person chose (`database: res_…`), resolved in
    /// their workspace: references go by name.
    pub(crate) existing_database: Option<String>,
}

/// What the `database` choice may be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DatabaseChoice {
    /// Create one when the app wants one (the default).
    Create,
    /// Attach none.
    None,
    /// Use this database resource (`res_…`).
    Existing(String),
}

impl DatabaseChoice {
    /// Parses the choice: `create`, `none` or `res_…`; anything else is refused.
    ///
    /// # Errors
    /// `invalid_input` for any other value.
    pub(crate) fn parse(choice: Option<&str>) -> Result<Self, OneError> {
        match choice {
            None | Some("create") => Ok(Self::Create),
            Some("none") => Ok(Self::None),
            Some(id)
                if id.len() > 4
                    && id.starts_with("res_")
                    && id[4..].bytes().all(|b| b.is_ascii_alphanumeric()) =>
            {
                Ok(Self::Existing(id.to_owned()))
            }
            Some(_) => Err(errors::invalid(
                "`database` is `create`, `none` or an existing database's id (res_…)",
            )),
        }
    }
}

/// What the plan builder looks up outside the detection.
pub(crate) struct Lookups<'a> {
    /// The permission of an installed action; `None` when no plugin provides it.
    pub(crate) permission: &'a dyn Fn(&str) -> Option<&'static str>,
    /// The workspace has a public (`none`) connection of the host already.
    pub(crate) public_connection: bool,
    /// The deployment pipeline is installed (`DeployRequests`, spec 031 / H10).
    pub(crate) deploy: bool,
    /// A builder is installed (`Builds`, H11; `deploy-fake`'s in tests).
    pub(crate) build: bool,
    /// A stack's resource and findings, mapped once for both by [`stack_of`] with the
    /// workspace's registries: `operations`
    /// plans its spec, and the plan's findings are its findings. `None` for another kind; a stack
    /// without it plans nothing, never a spec of its own.
    pub(crate) stack: Option<&'a stack::Mapped>,
}

/// The stack of `detection` mapped once ([`stack::mapped`]), with the names `choices` give and
/// what the workspace answered for its images' hosts: its spec is the plan's resource and its
/// findings are the plan's, so the two never differ. `None` for
/// another kind.
pub(crate) fn stack_of(
    detection: &Value,
    choices: &Choices,
    registries: &stack::Registries,
) -> Option<stack::Mapped> {
    (detection["kind"] == "stack")
        .then(|| stack::mapped(detection, &given_names(detection, choices), registries))
}

/// What a flow's program checks itself, beside its operations' own permissions: it reads the
/// resources and releases it reports (`resources:read`), and reads the programs of a resource
/// `undo` would take back, to keep what others deploy (`programs:read`). The plan asks the person
/// for them.
pub(crate) const PROGRAM_READS: [&str; 2] = ["resources:read", "programs:read"];

/// What the program lists the workspace's connections with (`sources.connections`). It must find
/// the public connection a reused operation names, so the plan asks it then, and only then: an
/// image, or a repository read through the workspace's own connection, has no connection operation,
/// and a connection the flow makes is answered by its own call. The run holds it whenever the
/// creator does (`create::needed_permissions`): a retry checks that the connection it made is still
/// there, and the head is read through the workspace's connection; without it the retry trusts its
/// step and the pipeline reads the head itself.
pub(crate) const CONNECTION_READ: &str = "sources:read";

/// The operation that makes or reuses the workspace's public connection.
const CONNECTION_OP: &str = "ensure_connection";

/// Whether operations, as `(op, reused)`, reuse the workspace's public connection.
pub(crate) fn reuses_connection<'a>(ops: impl IntoIterator<Item = (&'a str, bool)>) -> bool {
    ops.into_iter()
        .any(|(op, reused)| reused && op == CONNECTION_OP)
}

/// Placement checks that the caller may use the workspace's targets: `resources.create` places
/// what it makes on the plan's target, or, without one, on the environment's default placement.
pub(crate) const PLACEMENT: &str = "compute:read";

/// The action that makes a resource (the app, and the database without the `databases` plugin),
/// and so places it.
const MAKES_RESOURCE: &str = "resources.create";

/// The action that makes the flow's database when the `databases` plugin runs (spec 035 /
/// H14): it stores the spec naming its major and flavour, makes the credentials
/// before it answers, and places the database through `resources.create`.
const MAKES_DATABASE: &str = "databases.create";

/// Whether operations, as `(action, reused)`, make a resource: one that runs `resources.create`
/// (or `databases.create`, which runs it) places what it makes, on the plan's target or on the
/// environment's default placement, so the flow needs [`PLACEMENT`].
/// The plan and the run both ask here.
pub(crate) fn makes_resources<'a>(ops: impl IntoIterator<Item = (Option<&'a str>, bool)>) -> bool {
    ops.into_iter()
        .any(|(action, reused)| !reused && matches!(action, Some(MAKES_RESOURCE | MAKES_DATABASE)))
}

/// What `undo` clears the protection of the flow's own database with. Not asked by the plan: a
/// member's role does not hold it, and without it a failure before the deploy keeps the database
/// (and so its project), which the flow's result says.
pub(crate) const UNDO_PROTECTED: &str = "resources:delete";

/// The permissions a flow's program needs from the person who asks, beside its operations'
/// actions: the reads it makes itself, the connections' list when an operation reuses the
/// workspace's public connection (`reuses`, from [`reuses_connection`]), and placement when an
/// operation makes a resource (`places`, from [`makes_resources`]).
pub(crate) fn program_needs(places: bool, reuses: bool) -> impl Iterator<Item = &'static str> {
    PROGRAM_READS
        .into_iter()
        .chain(reuses.then_some(CONNECTION_READ))
        .chain(places.then_some(PLACEMENT))
}

/// What a token the plan asks for beside its actions' is for, as a blocker names it.
pub(crate) fn needed_for(token: &str) -> &'static str {
    match token {
        "deployments:create" => "deploy",
        PLACEMENT => "placement of what the flow creates",
        "programs:read" => "undo, to keep what others deploy",
        CONNECTION_READ => "finding the workspace's public connection the flow reuses",
        _ => "the flow's own reads",
    }
}

/// The label every resource a flow creates carries: `deploy-flow=<dfl_…>` (a label key is
/// `[a-z][a-z0-9_.-]`; `ever.*` keys are the platform's).
pub(crate) const FLOW_LABEL: &str = "deploy-flow";

/// The name of the database a flow creates for `resource`.
pub(crate) fn database_name_for(resource: &str) -> String {
    slug(&format!("{resource}-db"), 41, "db")
}

/// A lower-case slug of `[a-z][a-z0-9-]` at most `max` long; `fallback` when nothing is left.
pub(crate) fn slug(text: &str, max: usize, fallback: &str) -> String {
    let base = ever_one_vcs_api::repo_slug(text);
    let trimmed: String = base
        .trim_start_matches(|c: char| !c.is_ascii_lowercase())
        .chars()
        .take(max)
        .collect();
    let trimmed = trimmed.trim_end_matches('-').to_owned();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// The git ref block of a source, from the kind detection decided (`source.ref_kind`): a branch
/// (also when the kind is unknown: detection warned about it), a tag, or a commit (its full id);
/// `true` when the ref is pinned (a tag or a commit: a push never moves it).
fn ref_block(source: &Value) -> (Value, bool) {
    let git_ref = str_of(source, "ref").unwrap_or("main");
    match str_of(source, "ref_kind") {
        Some("tag") => (json!({ "tag": git_ref }), true),
        Some("commit") => {
            let full = str_of(source, "commit")
                .filter(|c| c.starts_with(git_ref))
                .unwrap_or(git_ref);
            (json!({ "commit": full }), true)
        }
        _ => (json!({ "branch": git_ref }), false),
    }
}

/// The operations a create would run, and what it skips (pure: the detection, the choices and
/// two lookups decide it).
#[allow(
    clippy::too_many_lines,
    reason = "one operation after another, in apply order"
)]
pub(crate) fn operations(
    detection: &Value,
    choices: &Choices,
    names: &PlanNames,
    lookups: &Lookups<'_>,
) -> (Vec<Op>, Vec<Skip>) {
    let mut ops: Vec<Op> = Vec::new();
    let mut skipped: Vec<Skip> = Vec::new();
    let kind = str_of(detection, "kind");
    if detection["found"] != Value::Bool(true) || kind.is_none() {
        return (ops, skipped);
    }
    // A stack is planned from its mapping alone, made once with the plan's findings
    // ([`stack_of`]): without it nothing is planned.
    let stacked = kind == Some("stack");
    let stack_spec = match lookups.stack {
        Some(stack) if stacked => Some(&stack.spec),
        _ if stacked => return (ops, skipped),
        _ => None,
    };
    let source = &detection["source"];
    let image = str_of(source, "image");
    let host = str_of(source, "host").unwrap_or_default();
    let repo = str_of(source, "repo").unwrap_or_default();
    let connection = str_of(source, "connection");
    let mut push = |op: Op, skipped: &mut Vec<Skip>| -> Option<u32> {
        let Some(action) = op.action else {
            let seq = u32::try_from(ops.len() + 1).unwrap_or(u32::MAX);
            ops.push(Op { seq, ..op });
            return Some(seq);
        };
        if let Some(permission) = (lookups.permission)(action) {
            let seq = u32::try_from(ops.len() + 1).unwrap_or(u32::MAX);
            ops.push(Op {
                seq,
                permission: Some(permission),
                ..op
            });
            Some(seq)
        } else {
            skipped.push(Skip {
                op: op.op,
                subject: op.subject,
                reason: "action_unavailable",
            });
            None
        }
    };
    let op = |name: &'static str, subject: &str, action: Option<&'static str>, input: Value| Op {
        seq: 0,
        op: name,
        subject: subject.to_owned(),
        action,
        permission: None,
        input,
        reuse: false,
        after: Vec::new(),
    };

    // 1. A public repository gets the workspace's public connection of its host (deviation D3):
    // `sources.connect_public` makes it when the workspace has none (one for two flows at once),
    // and needs `sources:write`, not the `sources:manage` of a credential (a member's first public
    // deploy is not blocked).
    let mut connection_seq = None;
    let connection_ref = match (image, connection) {
        (Some(_), _) => None,
        (None, Some(c)) => Some(c.to_owned()),
        (None, None) => {
            connection_seq = push(
                Op {
                    reuse: lookups.public_connection,
                    ..op(
                        CONNECTION_OP,
                        host,
                        Some("sources.connect_public"),
                        json!({ "host": host }),
                    )
                },
                &mut skipped,
            );
            Some("${connection}".to_owned())
        }
    };
    // 2. The project.
    let project_seq = if names.project_exists {
        skipped.push(Skip {
            op: "create_project",
            subject: names.project.clone(),
            reason: "exists",
        });
        None
    } else {
        push(
            op(
                "create_project",
                &names.project,
                Some("projects.create"),
                json!({ "name": names.project, "kind": "app" }),
            ),
            &mut skipped,
        )
    };
    let project_ref = if names.project_exists {
        names.project.clone()
    } else {
        "${project}".to_owned()
    };
    // 3. A custom environment (the built-in ones come with every project).
    let environment_seq = if BUILT_IN_ENVIRONMENTS.contains(&names.environment.as_str())
        || names.environment_exists
    {
        None
    } else {
        push(
            Op {
                after: project_seq.into_iter().collect(),
                ..op(
                    "create_environment",
                    &names.environment,
                    Some("resources.environments.create"),
                    json!({ "project": project_ref, "name": names.environment }),
                )
            },
            &mut skipped,
        )
    };
    let base_after: Vec<u32> = project_seq.into_iter().chain(environment_seq).collect();
    // What the plan creates runs where the person chose (in the hash, so another target is
    // another plan); without a choice, the environment's default placement.
    let placed = |mut input: Value| {
        if let Some(target) = &names.target {
            input["placement"] = json!({ "target": target });
        }
        input
    };
    // 4. A database the app wants: one per flow; a cache waits for its engine (H14).
    let wants: Vec<&Value> = detection["wants"]
        .as_array()
        .map(|w| w.iter().collect())
        .unwrap_or_default();
    let mut databases = wants
        .iter()
        .filter(|x| x["kind"] == "database")
        .filter_map(|x| x["engine"].as_str());
    let wanted_db = databases.next();
    for engine in databases {
        skipped.push(Skip {
            op: "create_database",
            subject: engine.to_owned(),
            reason: "one_database_per_flow",
        });
    }
    for cache in wants.iter().filter(|x| x["kind"] == "cache") {
        skipped.push(Skip {
            op: "create_cache",
            subject: cache["engine"].as_str().unwrap_or("cache").to_owned(),
            reason: "cache_unavailable",
        });
    }
    let mut database_name: Option<String> = None;
    let mut database_seq = None;
    match (
        wanted_db,
        DatabaseChoice::parse(choices.database.as_deref()),
    ) {
        (_, Ok(DatabaseChoice::None)) => {
            if let Some(engine) = wanted_db {
                skipped.push(Skip {
                    op: "create_database",
                    subject: engine.to_owned(),
                    reason: "not_wanted",
                });
            }
        }
        (_, Ok(DatabaseChoice::Existing(_))) => {
            database_name.clone_from(&names.existing_database);
        }
        (Some(engine), Ok(DatabaseChoice::Create)) => {
            let name = database_name_for(&names.resource);
            // With the `databases` plugin the database names its major and has its
            // credentials when the step ends; without it, `resources.create` makes it as before.
            let mut input = json!({ "project": project_ref, "environment": names.environment,
                "name": name, "spec": { "engine": engine } });
            let action = if (lookups.permission)(MAKES_DATABASE).is_some() {
                MAKES_DATABASE
            } else {
                input["kind"] = json!("database");
                MAKES_RESOURCE
            };
            database_seq = push(
                Op {
                    after: base_after.clone(),
                    ..op("create_database", &name, Some(action), placed(input))
                },
                &mut skipped,
            );
            database_name = Some(name);
        }
        _ => {}
    }
    // 5. The resource.
    let plan = &detection["plan"];
    let start = choices
        .build
        .as_ref()
        .and_then(|b| b.start.clone())
        .or_else(|| str_of(plan, "start").map(str::to_owned));
    let port = detection["port"].as_u64();
    let mut process = json!({ "name": "web" });
    if let Some(start) = &start {
        process["command"] = json!(["sh", "-c", start]);
    }
    if let Some(port) = port {
        process["ports"] = json!([{ "name": "http", "port": port, "expose": "public" }]);
    }
    // A stack runs and builds what its file says: a start command or a
    // builder asked for it is said, never dropped without a word.
    if stacked {
        if let Some(start) = choices.build.as_ref().and_then(|b| b.start.as_deref()) {
            skipped.push(Skip {
                op: "set_start",
                subject: format!("start: {start}"),
                reason: "stack_runs_its_services",
            });
        }
        if detection["detected_builder"].is_string()
            && let Some(builder) = str_of(detection, "builder")
        {
            skipped.push(Skip {
                op: "set_builder",
                subject: builder.to_owned(),
                reason: "stack_builds_its_services",
            });
        }
    }
    let mut spec = if let Some(stack_spec) = stack_spec {
        // One resource of kind `stack`: its processes, volumes, route and build come
        // from the services, and its findings are the plan's ([`stack_of`]).
        stack_spec.clone()
    } else {
        json!({ "processes": [process] })
    };
    if port.is_some() && !stacked {
        spec["routes"] = json!([{ "name": "web", "process": "web", "port": "http" }]);
    }
    // A builder the person asked for (the detection then keeps the rules' one in
    // `detected_builder`) is the app's build strategy. With none asked nothing is written, so
    // the plan is the one it was.
    if !stacked
        && detection["detected_builder"].is_string()
        && let Some(builder) = str_of(detection, "builder")
    {
        spec["build"] = json!({ "strategy": builder });
        // A static site's folder of files, as detected: what is served.
        if builder == "static"
            && let Some(dir) = str_of(plan, "static_output")
        {
            spec["build"]["output_dir"] = json!(dir);
        }
    }
    // Install and build commands go in the kind's `build` block (H11), not in this build.
    if let Some(build) = &choices.build {
        for (step, command) in [("install", &build.install), ("build", &build.build)] {
            if let Some(command) = command {
                skipped.push(Skip {
                    op: "set_build",
                    subject: format!("{step}: {command}"),
                    reason: "build_block_unavailable",
                });
            }
        }
    }
    let (git_ref_block, pinned) = ref_block(source);
    if let Some(image) = image {
        spec["image"] = json!(image);
    } else {
        let auto = if connection.is_some() && choices.push != Some(false) && !pinned {
            "push"
        } else {
            "off"
        };
        let mut git = json!({
            "kind": "git", "connection": connection_ref, "repo": repo,
            "ref": git_ref_block, "auto": auto,
        });
        if let Some(root) = str_of(detection, "root").filter(|r| !r.is_empty()) {
            git["root_dir"] = json!(root);
        }
        spec["source"] = git;
    }
    let mut resource_after = base_after.clone();
    resource_after.extend(connection_seq);
    resource_after.extend(database_seq);
    let resource_seq = push(
        Op {
            after: resource_after,
            ..op(
                "create_resource",
                &names.resource,
                Some("resources.create"),
                placed(
                    json!({ "project": project_ref, "environment": names.environment,
                        "kind": if stacked { "stack" } else { "app" }, "name": names.resource,
                        "spec": spec, "labels": { FLOW_LABEL: "${flow}" } }),
                ),
            )
        },
        &mut skipped,
    );
    // 6. Variables, by name.
    let mut variable_seqs = Vec::new();
    let detected: Vec<&Value> = detection["variables"]
        .as_array()
        .map(|v| v.iter().collect())
        .unwrap_or_default();
    let mut planned_names: Vec<String> = Vec::new();
    let mut variable_op = |name: &str, source: ValueSource, skipped: &mut Vec<Skip>| {
        if resource_seq.is_none() {
            return;
        }
        let input = match source {
            ValueSource::Default => {
                skipped.push(Skip {
                    op: "set_variable",
                    subject: name.to_owned(),
                    reason: "app_default",
                });
                return;
            }
            ValueSource::Given => {
                json!({ "resource": "${resource}", "name": name, "value": "${given}" })
            }
            ValueSource::Generated => json!({ "resource": "${resource}", "name": name,
                "generator": { "type": "password", "length": 32, "charset": "alnum" } }),
            ValueSource::Reference => {
                let Some(db) = &database_name else {
                    skipped.push(Skip {
                        op: "set_variable",
                        subject: name.to_owned(),
                        reason: "nothing_to_reference",
                    });
                    return;
                };
                json!({ "resource": "${resource}", "name": name,
                        "value": format!("${{{{ {db}.url }}}}") })
            }
        };
        let mut after: Vec<u32> = resource_seq.into_iter().collect();
        after.extend(database_seq);
        if let Some(seq) = push(
            Op {
                after,
                ..op("set_variable", name, Some("variables.set"), input)
            },
            skipped,
        ) {
            variable_seqs.push(seq);
        }
    };
    for v in &detected {
        let Some(name) = v["name"].as_str() else {
            continue;
        };
        planned_names.push(name.to_owned());
        let chosen = choices.variables.get(name).copied();
        let source = chosen.or_else(|| {
            if v["provided_by"] == "database" && database_name.is_some() {
                Some(ValueSource::Reference)
            } else if v["has_default"] == Value::Bool(true) {
                // A secret-looking name never runs on the sample's value (an app's development
                // secret): a value is generated, shown in the plan; the
                // person chooses `default` to keep the app's own.
                Some(if v["secret_like"] == Value::Bool(true) {
                    ValueSource::Generated
                } else {
                    ValueSource::Default
                })
            } else {
                None
            }
        });
        if let Some(source) = source {
            variable_op(name, source, &mut skipped);
        }
    }
    for (name, source) in &choices.variables {
        if !planned_names.contains(name) {
            variable_op(name, *source, &mut skipped);
        }
    }
    // 7. The domain: the edge (H06) is not installed in this build.
    skipped.push(Skip {
        op: "bind_domain",
        subject: choices
            .domain
            .clone()
            .unwrap_or_else(|| "generated".to_owned()),
        reason: "edge_unavailable",
    });
    // 8. Push to deploy: the source's `auto: push` registers it.
    if image.is_none() && resource_seq.is_some() {
        if connection.is_none() {
            skipped.push(Skip {
                op: "register_trigger",
                subject: repo.to_owned(),
                reason: "no_connection_for_push",
            });
        } else if pinned {
            skipped.push(Skip {
                op: "register_trigger",
                subject: repo.to_owned(),
                reason: "pinned_ref",
            });
        } else if choices.push == Some(false) {
            skipped.push(Skip {
                op: "register_trigger",
                subject: repo.to_owned(),
                reason: "push_off",
            });
        } else {
            push(
                Op {
                    after: resource_seq.into_iter().collect(),
                    ..op("register_trigger", repo, None, json!({ "auto": "push" }))
                },
                &mut skipped,
            );
        }
    }
    // 9. The first deploy, through the pipeline (`DeployRequests`, keyed by the flow): an image
    // by digest needs no build; a Git kind needs a builder (H11), and plans `builder_unavailable`
    // until one is installed.
    if let Some(resource_seq) = resource_seq {
        let source = if image.is_some() {
            lookups
                .deploy
                .then(|| json!({ "kind": "image", "reference": image }))
                .ok_or("deploy_unavailable")
        } else if lookups.deploy && lookups.build {
            Ok(json!({ "kind": "head" }))
        } else {
            Err("builder_unavailable")
        };
        match source {
            Ok(source) => {
                let mut after = vec![resource_seq];
                after.extend(variable_seqs);
                push(
                    Op {
                        after,
                        permission: Some("deployments:create"),
                        ..op("deploy", &names.resource, None, json!({ "source": source }))
                    },
                    &mut skipped,
                );
            }
            Err(reason) => skipped.push(Skip {
                op: "deploy",
                subject: names.resource.clone(),
                reason,
            }),
        }
    }
    (ops, skipped)
}

/// `value` with every object's keys sorted, printed without whitespace.
pub(crate) fn canonical(value: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> =
                    map.iter().map(|(k, v)| (k, sorted(v))).collect();
                let mut out = serde_json::Map::new();
                for (k, v) in ordered {
                    out.insert(k.clone(), v);
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

/// The plan's hash: SHA-256 of `{version, source without commit, operations, skipped}` in
/// canonical JSON. The commit, the findings and the texts stay out, so a push between plan and
/// create does not change it; what the plan leaves undone (a build command it cannot apply, a
/// domain it cannot bind) is in, so two plans that differ only there differ.
pub(crate) fn plan_hash(source: &Value, operations: &Value, skipped: &Value) -> String {
    let mut source = source.clone();
    if let Some(map) = source.as_object_mut() {
        map.remove("commit");
    }
    let doc = json!({ "version": VERSION, "source": source, "operations": operations,
                      "skipped": skipped });
    hex::encode(Sha256::digest(canonical(&doc).as_bytes()))
}

/// The pre-flight input of a plan.
pub(crate) fn preflight_input(
    cx: &ActionContext,
    detection: &Value,
    choices: &Choices,
    names: &PlanNames,
    target: Option<String>,
    ops: &[Op],
) -> PreflightInput {
    let mut input = PreflightInput::new(cx.workspace, cx.principal.clone());
    input.kind = str_of(detection, "kind").map(str::to_owned);
    input.builder = str_of(detection, "builder").map(str::to_owned);
    input.target = target;
    let source = &detection["source"];
    input.source = Some(SourceFacts {
        host: str_of(source, "host").map(str::to_owned),
        repo: str_of(source, "repo")
            .or(str_of(source, "address"))
            .map(str::to_owned),
        connection: str_of(source, "connection").map(str::to_owned),
        git_ref: str_of(source, "ref").map(str::to_owned),
        commit: str_of(source, "commit").map(str::to_owned),
        public: str_of(source, "visibility").map(|v| v == "public"),
        image: str_of(source, "image").map(str::to_owned),
    });
    if let Some(port) = detection["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
    {
        input.ports.push(PortWant {
            port,
            protocol: "tcp".into(),
            published: false,
            service: None,
        });
    }
    let planned = |name: &str| {
        ops.iter()
            .any(|o| o.op == "set_variable" && o.subject == name)
    };
    let mut seen: Vec<String> = Vec::new();
    for v in detection["variables"].as_array().into_iter().flatten() {
        let Some(name) = v["name"].as_str() else {
            continue;
        };
        seen.push(name.to_owned());
        input.variables.push(VariableWant {
            name: name.to_owned(),
            required: v["required"] == Value::Bool(true),
            has_value: planned(name)
                || v["has_default"] == Value::Bool(true)
                || choices.variables.get(name) == Some(&ValueSource::Default),
        });
    }
    for name in choices.variables.keys() {
        if !seen.contains(name) {
            input.variables.push(VariableWant {
                name: name.clone(),
                required: false,
                has_value: planned(name),
            });
        }
    }
    input.names = Names {
        project: names.project.clone(),
        project_exists: names.project_exists,
        environment: names.environment.clone(),
        resource: names.resource.clone(),
        database: ops
            .iter()
            .find(|o| o.op == "create_database")
            .map(|o| o.subject.clone()),
    };
    input.domain = Some(DomainWant {
        host: choices.domain.clone().filter(|d| d != "generated"),
    });
    let wanted = detection["wants"]
        .as_array()
        .and_then(|w| w.iter().find(|x| x["kind"] == "database"));
    if let Some(engine) = wanted.and_then(|w| w["engine"].as_str())
        && choices.database.as_deref() != Some("none")
    {
        input.database = Some(DatabaseWant {
            engine: engine.to_owned(),
            existing: choices.database.clone().filter(|d| d.starts_with("res_")),
        });
    }
    // What create will run. A reused operation (the workspace's public connection) runs nothing
    // while what it reuses is there, but the run makes it again when it is gone since the plan: its
    // own action is asked too.
    input.actions = ops
        .iter()
        .filter_map(|o| o.action.map(str::to_owned))
        .collect();
    input.actions.sort();
    input.actions.dedup();
    input.permissions = ops
        .iter()
        .filter(|o| o.action.is_none())
        .filter_map(|o| o.permission.map(str::to_owned))
        .collect();
    // What the program checks itself: asked of the person now,
    // so a key or role without it is refused at plan time, not dropped from the run at create.
    if !ops.is_empty() {
        let places = makes_resources(ops.iter().map(|o| (o.action, o.reuse)));
        let reuses = reuses_connection(ops.iter().map(|o| (o.op, o.reuse)));
        input
            .permissions
            .extend(program_needs(places, reuses).map(str::to_owned));
    }
    input.permissions.sort();
    input.permissions.dedup();
    input
}

/// Findings of a detection followed by the checks', each `(code, subject)` once. A stack's own
/// findings (`stack.*`) are the plan's too, since the plan plans the stack: a blocker of them
/// blocks it and asks for its next action.
pub(crate) fn merge(detection: &Value, checks: Vec<Finding>) -> Vec<Finding> {
    let mut out: Vec<Finding> = detection["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| serde_json::from_value::<Finding>(f.clone()).ok())
        .collect();
    for f in checks {
        if !out
            .iter()
            .any(|o| o.code == f.code && o.subject == f.subject)
        {
            out.push(f);
        }
    }
    out
}

/// The names a plan uses: the person's, else derived from the repository.
pub(crate) async fn names(
    deps: &Deps,
    cx: &ActionContext,
    detection: &Value,
    choices: &Choices,
    target: Option<String>,
) -> Result<PlanNames, OneError> {
    let existing_database = match DatabaseChoice::parse(choices.database.as_deref())? {
        DatabaseChoice::Existing(id) => Some(existing_database(deps, cx, &id).await?),
        DatabaseChoice::Create | DatabaseChoice::None => None,
    };
    let source = &detection["source"];
    let base = str_of(source, "repo")
        .and_then(|r| r.rsplit('/').next())
        .or_else(|| {
            str_of(source, "image")
                .and_then(|i| i.rsplit('/').next())
                .and_then(|i| i.split([':', '@']).next())
        })
        .unwrap_or("app");
    let project = choices
        .project
        .clone()
        .unwrap_or_else(|| slug(base, 60, "app"));
    let environment = choices
        .environment
        .clone()
        .unwrap_or_else(|| "production".to_owned());
    if let Some(name) = &choices.name {
        let valid = name.len() <= 41
            && name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid {
            return Err(errors::invalid("`name` is [a-z][a-z0-9-]{0,40}"));
        }
    }
    let resource = choices
        .name
        .clone()
        .unwrap_or_else(|| slug(base, 41, "web"));
    let existing = match deps.projects.resolve(cx.workspace, &project).await {
        Ok(p) => Some(p),
        Err(OneError::NotFound(_) | OneError::NotConfigured(_)) => None,
        Err(e) => return Err(e),
    };
    let mut environment_exists = BUILT_IN_ENVIRONMENTS.contains(&environment.as_str());
    if let Some(p) = &existing
        && !environment_exists
    {
        environment_exists = ever_one_plugin_api::invoke(
            &deps.actions,
            &deps.tenancy,
            cx,
            "resources.environments.list",
            json!({ "project": p.slug }),
        )
        .await
        .ok()
        .and_then(|v| {
            v.as_array()
                .or_else(|| v["environments"].as_array())
                .cloned()
        })
        .is_some_and(|envs| envs.iter().any(|e| e["name"] == environment.as_str()));
    }
    Ok(PlanNames {
        project: existing.as_ref().map_or(project, |p| p.slug.clone()),
        project_exists: existing.is_some(),
        environment,
        environment_exists,
        resource,
        target,
        existing_database,
    })
}

/// The name of the database `id` names, read as the person who plans: one of their workspace's
/// database resources, not deleted. Anything else is refused as one that does not exist.
async fn existing_database(deps: &Deps, cx: &ActionContext, id: &str) -> Result<String, OneError> {
    let refused = || errors::invalid(&format!("no database `{id}` in this workspace"));
    let found = match ever_one_plugin_api::invoke(
        &deps.actions,
        &deps.tenancy,
        cx,
        "resources.get",
        json!({ "resource": id }),
    )
    .await
    {
        Ok(found) => found,
        Err(OneError::NotFound(_) | OneError::Forbidden(_) | OneError::Invalid(_)) => {
            return Err(refused());
        }
        Err(e) => return Err(e),
    };
    let usable = found["kind"] == "database" && found["deleted_at"].is_null();
    match str_of(&found, "name") {
        Some(name) if usable => Ok(name.to_owned()),
        _ => Err(refused()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::stack::Registries;
    use super::{
        BuildChoice, Choices, DatabaseChoice, FLOW_LABEL, Lookups, Op, PlanNames, ValueSource,
        canonical, makes_resources, merge, operations, plan_hash, slug,
    };

    /// The operations of `detection` as `compute_plan` plans them: its stack mapped first, with
    /// `choices` and `registries` ([`super::stack_of`]), and
    /// `lookups` otherwise.
    fn planned(
        detection: &Value,
        choices: &Choices,
        lookups: &Lookups<'_>,
        registries: &Registries,
    ) -> (Vec<Op>, Vec<super::Skip>) {
        let stack = super::stack_of(detection, choices, registries);
        let lookups = Lookups {
            stack: stack.as_ref(),
            ..*lookups
        };
        operations(detection, choices, &names(), &lookups)
    }

    fn names() -> PlanNames {
        PlanNames {
            project: "shop".into(),
            project_exists: false,
            environment: "production".into(),
            environment_exists: true,
            resource: "shop".into(),
            target: None,
            existing_database: None,
        }
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "the lookup's signature: no action is ever missing here"
    )]
    fn every_action(_: &str) -> Option<&'static str> {
        Some("x:write")
    }

    fn detection() -> Value {
        json!({
            "found": true, "kind": "app", "builder": "detect", "port": 3000,
            "source": { "host": "fake", "repo": "acme/shop", "connection": null,
                        "visibility": "public", "ref": "main", "ref_kind": "branch",
                        "commit": "a1" },
            "branches": ["main"],
            "plan": { "start": "npm start" },
            "wants": [{ "kind": "database", "engine": "postgres", "because": [] }],
            "variables": [
                { "name": "DATABASE_URL", "required": true, "has_default": false, "provided_by": "database" },
                { "name": "SESSION_SECRET", "required": true, "has_default": false },
                { "name": "SITE", "required": false, "has_default": true }
            ]
        })
    }

    #[test]
    fn a_public_repository_plans_its_operations_in_apply_order() {
        let lookups = Lookups {
            permission: &every_action,
            public_connection: false,
            deploy: true,
            build: false,
            stack: None,
        };
        let (ops, skipped) = operations(&detection(), &Choices::default(), &names(), &lookups);
        let order: Vec<&str> = ops.iter().map(|o| o.op).collect();
        assert_eq!(
            order,
            [
                "ensure_connection",
                "create_project",
                "create_database",
                "create_resource",
                "set_variable"
            ]
        );
        let resource = &ops[3];
        assert_eq!(
            resource.input["spec"]["source"]["connection"],
            "${connection}"
        );
        assert_eq!(resource.input["spec"]["source"]["auto"], "off");
        assert_eq!(resource.after, [2, 1, 3]);
        assert_eq!(ops[4].subject, "DATABASE_URL");
        assert_eq!(ops[4].input["value"], "${{ shop-db.url }}");
        let reasons: Vec<(&str, &str)> = skipped.iter().map(|s| (s.op, s.reason)).collect();
        assert!(reasons.contains(&("set_variable", "app_default")));
        assert!(reasons.contains(&("bind_domain", "edge_unavailable")));
        assert!(reasons.contains(&("register_trigger", "no_connection_for_push")));
        assert!(reasons.contains(&("deploy", "builder_unavailable")));
        // No value anywhere: a given secret is a placeholder.
        let mut choices = Choices::default();
        choices
            .variables
            .insert("SESSION_SECRET".into(), ValueSource::Given);
        let (ops, _) = operations(&detection(), &choices, &names(), &lookups);
        let secret = ops.iter().find(|o| o.subject == "SESSION_SECRET").unwrap();
        assert_eq!(secret.input["value"], "${given}");
    }

    /// A secret-looking variable the sample gives a value (an app's
    /// development secret) runs on a generated value, shown in the plan, never on the sample's;
    /// another variable with a sample value keeps the app's own (the control), and a person's
    /// choice still wins.
    #[test]
    fn a_secret_with_a_sample_value_is_generated_never_the_sample() {
        let lookups = Lookups {
            permission: &every_action,
            public_connection: false,
            deploy: true,
            build: false,
            stack: None,
        };
        let mut found = detection();
        found["variables"] = json!([
            { "name": "JWT_SECRET", "required": true, "has_default": true, "secret_like": true },
            { "name": "NODE_ENV", "required": false, "has_default": true, "secret_like": false }
        ]);
        let (ops, skipped) = operations(&found, &Choices::default(), &names(), &lookups);
        let jwt = ops
            .iter()
            .find(|o| o.subject == "JWT_SECRET")
            .expect("the secret is set");
        assert_eq!(jwt.input["generator"]["type"], "password");
        assert!(ops.iter().all(|o| o.subject != "NODE_ENV"));
        assert!(
            skipped
                .iter()
                .any(|s| s.subject == "NODE_ENV" && s.reason == "app_default")
        );
        let mut choices = Choices::default();
        choices
            .variables
            .insert("JWT_SECRET".into(), ValueSource::Default);
        let (ops, _) = operations(&found, &choices, &names(), &lookups);
        assert!(
            ops.iter().all(|o| o.subject != "JWT_SECRET"),
            "the person chose the app's own"
        );
    }

    #[test]
    fn nothing_found_plans_nothing_and_missing_actions_are_skipped() {
        let lookups = Lookups {
            permission: &every_action,
            public_connection: false,
            deploy: true,
            build: false,
            stack: None,
        };
        let missing = json!({ "found": false, "kind": null });
        let (ops, skipped) = operations(&missing, &Choices::default(), &names(), &lookups);
        assert!(ops.is_empty() && skipped.is_empty());
        let none = |action: &str| (action != "resources.create").then_some("x:write");
        let lookups = Lookups {
            permission: &none,
            public_connection: true,
            deploy: true,
            build: false,
            stack: None,
        };
        let (ops, skipped) = operations(&detection(), &Choices::default(), &names(), &lookups);
        assert!(ops[0].reuse, "the public connection exists already");
        assert!(ops.iter().all(|o| o.action != Some("resources.create")));
        assert!(
            skipped
                .iter()
                .any(|s| s.op == "create_resource" && s.reason == "action_unavailable")
        );
    }

    #[test]
    fn the_hash_ignores_the_commit_and_key_order_and_follows_every_input() {
        let source = json!({ "host": "fake", "repo": "a/b", "commit": "c1" });
        let ops =
            json!([{ "seq": 1, "op": "create_project", "input": { "name": "x", "kind": "app" } }]);
        let none = json!([]);
        let a = plan_hash(&source, &ops, &none);
        let moved = json!({ "repo": "a/b", "commit": "c2", "host": "fake" });
        assert_eq!(
            a,
            plan_hash(&moved, &ops, &none),
            "another commit, another key order"
        );
        let other =
            json!([{ "seq": 1, "op": "create_project", "input": { "name": "y", "kind": "app" } }]);
        assert_ne!(
            a,
            plan_hash(&source, &other, &none),
            "control: another input"
        );
        let skipped = json!([{ "op": "set_build", "subject": "install: npm ci",
                               "reason": "build_block_unavailable" }]);
        assert_ne!(
            a,
            plan_hash(&source, &ops, &skipped),
            "what is skipped is hashed"
        );
        assert_eq!(
            canonical(&json!({ "b": 1, "a": { "d": 2, "c": 3 } })),
            r#"{"a":{"c":3,"d":2},"b":1}"#
        );
        let _ = BTreeMap::<String, String>::new();
    }

    fn lookups_all() -> Lookups<'static> {
        Lookups {
            permission: &every_action,
            public_connection: false,
            deploy: true,
            build: false,
            stack: None,
        }
    }

    /// A plan with no target still makes a database and an
    /// app, which `resources.create` places on the environment's default placement, so the plan
    /// asks `compute:read` with or without a target. A stack that wants no database makes its
    /// own resource, so it asks it too. The control: a
    /// detection that found nothing plans no operation and does not ask it.
    #[test]
    fn a_plan_that_makes_a_resource_asks_placement_with_or_without_a_target() {
        let cx = ever_one_plugin_api::ActionContext {
            principal: ever_one_core::Principal::Anonymous,
            workspace: ever_one_core::WorkspaceId::new(),
        };
        let asks = |detection: &Value| {
            let (ops, _) = planned(
                detection,
                &Choices::default(),
                &lookups_all(),
                &Registries::default(),
            );
            assert!(ops.iter().all(|o| o.input.get("placement").is_none()));
            super::preflight_input(&cx, detection, &Choices::default(), &names(), None, &ops)
                .permissions
        };
        let asked = asks(&detection());
        assert!(asked.iter().any(|p| p == "compute:read"), "{asked:?}");
        let mut stack = detection();
        stack["kind"] = json!("stack");
        stack["wants"] = json!([]);
        let asked = asks(&stack);
        assert!(
            asked.iter().any(|p| p == "compute:read"),
            "a stack: {asked:?}"
        );
        let mut nothing = detection();
        nothing["found"] = json!(false);
        let asked = asks(&nothing);
        assert!(
            !asked.iter().any(|p| p == "compute:read"),
            "the control: {asked:?}"
        );
    }

    /// The plan asks `sources:read` (the program's list
    /// of connections) only when it reuses the workspace's public connection, and then asks the
    /// reused operation's own action too (`sources.connect_public`, made again when the connection
    /// is gone). A connection the flow makes asks its action and no list; an image asks neither.
    #[test]
    fn a_plan_asks_the_connections_list_only_when_it_reuses_one_and_the_reused_action_too() {
        let cx = ever_one_plugin_api::ActionContext {
            principal: ever_one_core::Principal::Anonymous,
            workspace: ever_one_core::WorkspaceId::new(),
        };
        let asks = |detection: &Value, public_connection: bool| {
            let lookups = Lookups {
                public_connection,
                ..lookups_all()
            };
            let (ops, _) = operations(detection, &Choices::default(), &names(), &lookups);
            let input =
                super::preflight_input(&cx, detection, &Choices::default(), &names(), None, &ops);
            (input.permissions, input.actions)
        };
        let lists = |p: &[String]| p.iter().any(|t| t == "sources:read");
        let connects = |a: &[String]| a.iter().any(|t| t == "sources.connect_public");
        let (permissions, actions) = asks(&detection(), true);
        assert!(lists(&permissions), "reused: {permissions:?}");
        assert!(connects(&actions), "reused, its own action: {actions:?}");
        let (permissions, actions) = asks(&detection(), false);
        assert!(!lists(&permissions), "made by the flow: {permissions:?}");
        assert!(connects(&actions), "made by the flow: {actions:?}");
        let image = json!({
            "found": true, "kind": "image", "builder": "image", "port": 8080,
            "source": { "image": "registry.example.com/acme/app:1", "pinned": false },
            "plan": {}, "variables": [], "wants": [], "roots": [], "findings": []
        });
        for public_connection in [true, false] {
            let (permissions, actions) = asks(&image, public_connection);
            assert!(!lists(&permissions), "an image: {permissions:?}");
            assert!(!connects(&actions), "an image: {actions:?}");
            assert!(
                permissions.iter().any(|t| t == "resources:read"),
                "the control: the program's own reads are still asked: {permissions:?}"
            );
        }
    }

    /// The default branch plans as a branch even when the listing
    /// failed (`branches` empty); a tag is pinned and registers no push trigger.
    #[test]
    fn the_ref_block_follows_the_detected_ref_kind() {
        let mut detection = detection();
        detection["branches"] = json!([]);
        detection["source"]["connection"] = json!("con_1");
        let (ops, skipped) = operations(&detection, &Choices::default(), &names(), &lookups_all());
        let resource = ops.iter().find(|o| o.op == "create_resource").unwrap();
        assert_eq!(
            resource.input["spec"]["source"]["ref"],
            json!({ "branch": "main" })
        );
        assert_eq!(resource.input["spec"]["source"]["auto"], "push");
        assert!(ops.iter().any(|o| o.op == "register_trigger"));
        assert_eq!(resource.input["labels"], json!({ FLOW_LABEL: "${flow}" }));
        assert_eq!(resource.input["labels"]["deploy-flow"], "${flow}");
        // The control: a tag is a tag, pinned, with no trigger.
        detection["source"]["ref"] = json!("v1.0");
        detection["source"]["ref_kind"] = json!("tag");
        let (ops, skipped_tag) =
            operations(&detection, &Choices::default(), &names(), &lookups_all());
        let resource = ops.iter().find(|o| o.op == "create_resource").unwrap();
        assert_eq!(
            resource.input["spec"]["source"]["ref"],
            json!({ "tag": "v1.0" })
        );
        assert_eq!(resource.input["spec"]["source"]["auto"], "off");
        assert!(skipped_tag.iter().any(|s| s.reason == "pinned_ref"));
        assert!(!skipped.iter().any(|s| s.reason == "pinned_ref"));
    }

    /// The chosen target is the placement of what the plan creates.
    #[test]
    fn the_chosen_target_places_the_resource_and_its_database() {
        let mut placed = names();
        placed.target = Some("tgt_1".into());
        let (ops, _) = operations(&detection(), &Choices::default(), &placed, &lookups_all());
        for op in ["create_database", "create_resource"] {
            let o = ops.iter().find(|o| o.op == op).unwrap();
            assert_eq!(o.input["placement"], json!({ "target": "tgt_1" }), "{op}");
        }
        // The control: no target, no placement (the environment's default applies).
        let (ops, _) = operations(&detection(), &Choices::default(), &names(), &lookups_all());
        assert!(ops.iter().all(|o| o.input.get("placement").is_none()));
    }

    /// `database` is `create`, `none` or `res_…`; an existing one is
    /// referenced by its name.
    #[test]
    fn the_database_choice_is_closed_and_an_existing_one_goes_by_name() {
        assert_eq!(DatabaseChoice::parse(None).unwrap(), DatabaseChoice::Create);
        assert_eq!(
            DatabaseChoice::parse(Some("none")).unwrap(),
            DatabaseChoice::None
        );
        assert_eq!(
            DatabaseChoice::parse(Some("res_01ABC")).unwrap(),
            DatabaseChoice::Existing("res_01ABC".into())
        );
        for bad in ["mydb", "res_", "res_a b", "postgres"] {
            assert!(DatabaseChoice::parse(Some(bad)).is_err(), "{bad}");
        }
        let mut chosen = names();
        chosen.existing_database = Some("main-db".into());
        let choices = Choices {
            database: Some("res_01ABC".into()),
            ..Choices::default()
        };
        let (ops, _) = operations(&detection(), &choices, &chosen, &lookups_all());
        assert!(ops.iter().all(|o| o.op != "create_database"));
        let reference = ops.iter().find(|o| o.subject == "DATABASE_URL").unwrap();
        assert_eq!(reference.input["value"], "${{ main-db.url }}");
    }

    /// What the plan cannot do is said, with
    /// the person's choice as the subject.
    #[test]
    fn build_commands_a_cache_and_a_second_database_are_skipped_with_a_reason() {
        let mut detection = detection();
        detection["wants"] = json!([
            { "kind": "database", "engine": "postgres", "because": [] },
            { "kind": "database", "engine": "mongodb", "because": [] },
            { "kind": "cache", "engine": "redis", "because": [] }
        ]);
        let choices = Choices {
            build: Some(BuildChoice {
                install: Some("npm ci".into()),
                build: Some("npm run build".into()),
                start: None,
            }),
            ..Choices::default()
        };
        let (ops, skipped) = operations(&detection, &choices, &names(), &lookups_all());
        let said: Vec<(&str, &str, &str)> = skipped
            .iter()
            .map(|s| (s.op, s.subject.as_str(), s.reason))
            .collect();
        assert!(said.contains(&("set_build", "install: npm ci", "build_block_unavailable")));
        assert!(said.contains(&(
            "set_build",
            "build: npm run build",
            "build_block_unavailable"
        )));
        assert!(said.contains(&("create_database", "mongodb", "one_database_per_flow")));
        assert!(said.contains(&("create_cache", "redis", "cache_unavailable")));
        assert_eq!(ops.iter().filter(|o| o.op == "create_database").count(), 1);
        // The control: without the choices and wants, none of it.
        let (_, plain) = operations(
            &super::tests::detection(),
            &Choices::default(),
            &names(),
            &lookups_all(),
        );
        assert!(plain.iter().all(|s| !matches!(
            s.reason,
            "build_block_unavailable" | "one_database_per_flow" | "cache_unavailable"
        )));
    }

    #[test]
    fn slugs_start_with_a_letter() {
        assert_eq!(slug("My Shop!", 41, "web"), "my-shop");
        assert_eq!(slug("42-things", 41, "web"), "things");
        assert_eq!(slug("!!!", 41, "web"), "web");
        assert_eq!(slug(&"a".repeat(80), 41, "web").len(), 41);
    }

    /// The plan's hash of `detection` with no choice, on an installation that deploys and builds
    /// and has no `databases.create` (an installation with it makes the database through it, a
    /// plan of its own; without it the plan is byte for byte the one before H14's action).
    fn hash_of(detection: &Value) -> String {
        let without_databases = |action: &str| (action != "databases.create").then_some("x:write");
        let lookups = Lookups {
            permission: &without_databases,
            public_connection: false,
            deploy: true,
            build: true,
            stack: None,
        };
        let (ops, skipped) = planned(
            detection,
            &Choices::default(),
            &lookups,
            &Registries::default(),
        );
        plan_hash(
            &detection["source"],
            &serde_json::to_value(&ops).unwrap_or_default(),
            &serde_json::to_value(&skipped).unwrap_or_default(),
        )
    }

    /// With no builder asked, a plan is byte for byte the one it was before
    /// the builder could be asked (its hash pinned from the code before), whatever builders the
    /// detection lists.
    #[test]
    fn with_no_builder_asked_a_plan_is_unchanged() {
        const BEFORE: &str = "d9390d4caea1ff57c3baa6c18fead3f248660afcad3bf6fc1cca7821bd32d8ca";
        assert_eq!(hash_of(&detection()), BEFORE);
        let mut listed = detection();
        listed["builders"] = json!(["detect", "static"]);
        assert_eq!(hash_of(&listed), BEFORE);
    }

    /// The hash of [`stack_detection`]'s plan from a version that skipped the stack
    /// (`stack_unavailable`, pinned from that code): the plan now plans it.
    const STACK_PLAN_HASH: &str =
        "c773729571a6d09ace7a4bfadb13516eceb835167f03e15463a28e6ae65a5b14";

    /// A stack's detection as an older version gave it: no services, no primary.
    fn stack_detection() -> Value {
        let mut stack = detection();
        stack["kind"] = json!("stack");
        stack["builder"] = json!("stack");
        stack["port"] = Value::Null;
        stack["plan"] = json!({});
        stack["wants"] = json!([]);
        stack
    }

    /// The digest the stack's `db` image is pinned by: a deploy runs an image by digest only.
    const DB_DIGEST: &str =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A stack of a built `web` that publishes 8080 and depends on `db`, and a `db` that runs
    /// its image, pinned by digest, with a named volume: `web` is the primary.
    fn stack_read() -> Value {
        let mut read = stack_detection();
        read["stack_file"] = json!("compose.yaml");
        read["services"] = json!([
            { "name": "web", "build": { "context": "web" }, "ports": [
                { "target": 8080, "published": 8080, "host_ip": null, "protocol": "tcp" }],
              "port_variables": [{ "path": "services.web.ports.0", "variable": "WEB_PORT", "source": "default" }],
              "volumes": [], "depends_on": [{ "service": "db", "condition": "started" }],
              "environment": ["DATABASE_URL"], "env_files": [], "expose": [],
              "not_carried": [] },
            { "name": "db", "image": format!("postgres@{DB_DIGEST}"), "ports": [],
              "port_variables": [],
              "volumes": [{ "kind": "volume", "source": "data",
                "target": "/var/lib/postgresql/data", "read_only": false }],
              "depends_on": [], "environment": ["POSTGRES_PASSWORD"], "env_files": [],
              "expose": [], "not_carried": [] }
        ]);
        read["primary"] = json!("web");
        read
    }

    /// A stack plans as one `create_resource` of kind
    /// `stack`, never skipped: its processes are named after the services, a service with no
    /// build runs its image (in full), a named volume is the kind's at 1024 MiB, only the
    /// primary has a route, its build is the stack strategy with the stack file, and it keeps
    /// the Git source and the first deploy as an app does: with a builder, else
    /// `builder_unavailable`.
    #[test]
    fn a_stack_plans_as_one_resource_of_kind_stack() {
        let read = stack_read();
        assert_ne!(hash_of(&read), STACK_PLAN_HASH, "the stack is planned");
        let (ops, skipped) = planned(
            &read,
            &Choices::default(),
            &lookups_all(),
            &Registries::default(),
        );
        assert!(
            !skipped.iter().any(|s| s.reason == "stack_unavailable"),
            "{skipped:?}"
        );
        let resources: Vec<&Op> = ops.iter().filter(|o| o.op == "create_resource").collect();
        assert_eq!(resources.len(), 1, "{ops:?}");
        let input = &resources[0].input;
        assert_eq!(input["kind"], "stack");
        let spec = &input["spec"];
        assert_eq!(
            spec["processes"],
            json!([
                { "name": "web", "ports": [{ "name": "p8080", "port": 8080, "expose": "public" }],
                  "depends_on": { "db": "started" } },
                { "name": "db", "image": format!("docker.io/library/postgres@{DB_DIGEST}"),
                  "mounts": [{ "volume": "data", "path": "/var/lib/postgresql/data" }] }
            ])
        );
        assert_eq!(
            spec["volumes"],
            json!([{ "name": "data", "kind": "named", "size_mib": 1024 }])
        );
        assert_eq!(
            spec["routes"],
            json!([{ "name": "web", "process": "web", "port": "p8080" }])
        );
        assert_eq!(
            spec["build"],
            json!({ "strategy": "stack", "compose_file": "compose.yaml" })
        );
        assert_eq!(spec["source"]["kind"], "git");
        assert!(
            !ops.iter().any(|o| o.op == "deploy")
                && skipped
                    .iter()
                    .any(|s| s.op == "deploy" && s.reason == "builder_unavailable"),
            "no builder: {ops:?} {skipped:?}"
        );
        let built = Lookups {
            build: true,
            ..lookups_all()
        };
        let (ops, _) = planned(&read, &Choices::default(), &built, &Registries::default());
        let deploy = ops.iter().find(|o| o.op == "deploy");
        assert_eq!(
            deploy.map(|o| &o.input["source"]),
            Some(&json!({ "kind": "head" })),
            "the first deploy: {ops:?}"
        );
    }

    /// A service that runs its image by tag is in the stack's
    /// spec once the workspace has a registry for the image's host, which the stack build pins
    /// the tag through; with none it blocks, and is not planned. The spec is mapped with the
    /// registries the findings are.
    #[test]
    fn a_stacks_tag_is_in_its_spec_only_where_a_registry_pins_it() {
        let mut read = stack_read();
        read["services"][1]["image"] = json!("postgres:17");
        let processes = |registries: &Registries| {
            let (ops, _) = planned(&read, &Choices::default(), &lookups_all(), registries);
            let resource = ops.iter().find(|o| o.op == "create_resource");
            resource.map(|o| o.input["spec"]["processes"].clone())
        };
        let pulled = Registries {
            connected: ["docker.io".to_owned()].into(),
            ..Registries::default()
        };
        assert_eq!(
            processes(&pulled),
            Some(json!([
                { "name": "web", "ports": [{ "name": "p8080", "port": 8080, "expose": "public" }],
                  "depends_on": { "db": "started" } },
                { "name": "db", "image": "docker.io/library/postgres:17",
                  "mounts": [{ "volume": "data", "path": "/var/lib/postgresql/data" }] }
            ])),
            "a registry for `docker.io` pins the tag"
        );
        let names_of = |processes: Option<Value>| -> Vec<String> {
            processes
                .and_then(|p| p.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|p| p["name"].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(
            names_of(processes(&Registries::default())),
            ["web"],
            "no registry pins the tag: `db` blocks and is not planned"
        );
    }

    /// A stack is mapped once, and the plan's resource is that
    /// mapping's spec, whatever the workspace's registries: the spec and the findings never
    /// differ. A stack with no mapping plans nothing, never a spec of its own; another kind has
    /// none and plans as before.
    #[test]
    fn a_stacks_spec_is_its_mappings() {
        let mut read = stack_read();
        read["services"][1]["image"] = json!("postgres:17");
        for registries in [
            Registries::default(),
            Registries {
                connected: ["docker.io".to_owned()].into(),
                ..Registries::default()
            },
        ] {
            let stack = super::stack_of(&read, &Choices::default(), &registries);
            let mapping = stack.as_ref().map(|s| s.spec.clone());
            let (ops, _) = planned(&read, &Choices::default(), &lookups_all(), &registries);
            let mut spec = ops
                .iter()
                .find(|o| o.op == "create_resource")
                .map(|o| o.input["spec"].clone())
                .unwrap_or_default();
            assert_eq!(spec["source"]["kind"], "git", "{spec}");
            if let Some(spec) = spec.as_object_mut() {
                spec.remove("source");
            }
            assert_eq!(Some(spec), mapping, "{registries:?}");
        }
        let (ops, skipped) = operations(&read, &Choices::default(), &names(), &lookups_all());
        assert!(ops.is_empty() && skipped.is_empty(), "{ops:?} {skipped:?}");
        assert!(
            super::stack_of(&detection(), &Choices::default(), &Registries::default()).is_none()
        );
        let (ops, _) = operations(&detection(), &Choices::default(), &names(), &lookups_all());
        assert!(ops.iter().any(|o| o.op == "create_resource"), "{ops:?}");
    }

    /// A stack's findings (`stack.*`) are its plan's, since the plan plans the stack: its blocker
    /// blocks the plan and asks for its next action; a check's finding is the plan's too.
    #[test]
    fn a_stacks_findings_are_its_plans() {
        let mut two = stack_read();
        two["primary"] = Value::Null;
        two["findings"] = json!([
            { "check": "detect", "code": "stack.no_primary", "level": "blocker",
              "subject": "stack", "next": "pick_port",
              "fix": "Several services publish a port. Choose the one to reach with `port`." },
            { "check": "detect", "code": "stack.unsupported", "level": "warning",
              "subject": "services.db.extends", "fix": "not mapped" }
        ]);
        let merged = merge(&two, Vec::new());
        let codes: Vec<&str> = merged.iter().map(|f| f.code.as_str()).collect();
        assert_eq!(codes, ["stack.no_primary", "stack.unsupported"]);
        assert!(ever_one_preflight_api::has_blocker(&merged), "{merged:?}");
        assert_eq!(crate::actions::next_actions(&two, &merged), ["pick_port"]);
        let check =
            ever_one_preflight_api::Finding::blocker("names", "name.taken", "shop", "taken");
        assert_eq!(merge(&two, vec![check.clone()]).len(), 3);
    }

    /// The plan's findings of `read`, its stack's own merged in as `compute_plan` merges them.
    fn stack_findings(read: &Value) -> Vec<ever_one_preflight_api::Finding> {
        let stack = super::stack_of(read, &Choices::default(), &Registries::default());
        merge(read, stack.map(|s| s.findings).unwrap_or_default())
    }

    /// A plan its stack blocks never says `ready`, even when no blocker asks
    /// for something: a bind mount (`./nginx.conf:/etc/nginx/nginx.conf:ro`) blocks the plan, and
    /// its next actions are empty.
    #[test]
    fn a_stack_its_blockers_stop_is_never_ready() {
        let mut read = stack_read();
        read["next_actions"] = json!(["ready"]);
        read["services"][1]["volumes"] = json!([{ "kind": "bind", "source": "./nginx.conf",
            "target": "/etc/nginx/nginx.conf", "read_only": true }]);
        let findings = stack_findings(&read);
        assert!(
            ever_one_preflight_api::has_blocker(&findings),
            "{findings:?}"
        );
        let next = crate::actions::next_actions(&read, &findings);
        assert!(!next.iter().any(|n| n == "ready"), "{next:?}");
    }

    /// A primary with no TCP route (it publishes a UDP port only) asks
    /// for a port, which the detection's own next actions no longer hold once a primary is
    /// chosen (`stack_next_actions`).
    #[test]
    fn a_primary_with_no_tcp_route_asks_for_a_port() {
        let mut read = stack_read();
        read["next_actions"] = json!(["set_variable"]);
        read["services"][0]["ports"] =
            json!([{ "target": 53, "published": 53, "host_ip": null, "protocol": "udp" }]);
        let findings = stack_findings(&read);
        assert_eq!(
            crate::actions::next_actions(&read, &findings),
            ["set_variable", "pick_port"]
        );
    }

    /// A start command or a builder asked for a stack is said, skipped with a
    /// reason, never dropped without a word: the stack strategy builds each service and runs
    /// what the stack file says.
    #[test]
    fn a_start_or_a_builder_asked_for_a_stack_is_said() {
        let mut read = stack_read();
        read["detected_builder"] = json!("stack");
        read["builder"] = json!("node");
        let choices = Choices {
            build: Some(BuildChoice {
                start: Some("npm start".into()),
                ..BuildChoice::default()
            }),
            ..Choices::default()
        };
        let (_, skipped) = planned(&read, &choices, &lookups_all(), &Registries::default());
        let said: Vec<(&str, &str, &str)> = skipped
            .iter()
            .map(|s| (s.op, s.subject.as_str(), s.reason))
            .collect();
        assert!(
            said.contains(&("set_start", "start: npm start", "stack_runs_its_services")),
            "{said:?}"
        );
        assert!(
            said.contains(&("set_builder", "node", "stack_builds_its_services")),
            "{said:?}"
        );
        let (ops, plain) = planned(
            &stack_read(),
            &Choices::default(),
            &lookups_all(),
            &Registries::default(),
        );
        assert!(ops.iter().any(|o| o.op == "create_resource"), "{ops:?}");
        assert!(
            !plain
                .iter()
                .any(|s| matches!(s.op, "set_start" | "set_builder")),
            "{plain:?}"
        );
    }

    /// The builder asked for (the detection says so with `detected_builder`) is the app's
    /// build strategy, and the app runs on the port that detection found; with none asked the
    /// spec has no build block.
    #[test]
    fn a_builder_asked_is_the_apps_build_strategy() {
        let lookups = Lookups {
            permission: &every_action,
            public_connection: false,
            deploy: true,
            build: true,
            stack: None,
        };
        let spec_of = |detection: &Value| {
            let (ops, _) = operations(detection, &Choices::default(), &names(), &lookups);
            ops.iter()
                .find(|o| o.op == "create_resource")
                .map(|o| o.input["spec"].clone())
                .unwrap_or_default()
        };
        assert!(spec_of(&detection()).get("build").is_none());
        let mut site = detection();
        site["kind"] = json!("static");
        site["builder"] = json!("static");
        site["detected_builder"] = json!("detect");
        site["port"] = json!(8080);
        site["plan"] = json!({ "static_output": "dist" });
        let spec = spec_of(&site);
        // The folder served goes with it.
        assert_eq!(
            spec["build"],
            json!({ "strategy": "static", "output_dir": "dist" })
        );
        assert_eq!(spec["processes"][0]["ports"][0]["port"], 8080);
        assert_eq!(spec["routes"][0]["port"], "http");
        assert!(spec["processes"][0].get("command").is_none(), "{spec}");
        assert_ne!(hash_of(&site), hash_of(&detection()), "another plan");
    }

    /// With the `databases` plugin the flow makes its database through
    /// `databases.create` (no `kind`: the action is the database kind's); without it, through
    /// `resources.create` as a `database` resource. Either places it, so the run holds placement.
    #[test]
    fn the_flows_database_is_made_by_databases_create_when_it_exists() {
        let (ops, _) = operations(&detection(), &Choices::default(), &names(), &lookups_all());
        let db = ops.iter().find(|o| o.op == "create_database").unwrap();
        assert_eq!(db.action, Some("databases.create"));
        assert!(db.input.get("kind").is_none(), "{}", db.input);
        assert_eq!(db.input["spec"], json!({ "engine": "postgres" }));
        assert!(makes_resources([(db.action, false)]));

        let without = |action: &str| (action != "databases.create").then_some("x:write");
        let lookups = Lookups {
            permission: &without,
            ..lookups_all()
        };
        let (ops, _) = operations(&detection(), &Choices::default(), &names(), &lookups);
        let db = ops.iter().find(|o| o.op == "create_database").unwrap();
        assert_eq!(db.action, Some("resources.create"));
        assert_eq!(db.input["kind"], "database");
    }
}
