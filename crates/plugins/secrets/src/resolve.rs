//! The configuration resolver (spec 030 / H09 decisions 5, 7–13): what a resource receives, as
//! names, plain values and pinned secret references, never a secret value. It fills the
//! `ConfigResolver` slot every consumer resolves through.
//!
//! 1. One indexed read loads the variables a resource may draw on (its own, its environment's,
//!    its project's and the workspace's, unnarrowed or narrowed to its environment's name).
//! 2. The injected set (decision 5): resource and environment variables always, shared
//!    (project, workspace) ones only when `inherit` is set; highest first: resource →
//!    environment → project (narrowed) → project → workspace (narrowed) → workspace. A variable
//!    whose phase does not reach the request's is not a candidate.
//! 3. Every value is parsed (unless `literal`) and its references walked (sync, depth ≤ 8,
//!    cycles refused with the path); then the outside facts the walk needs are fetched once
//!    (other resources' outputs, Zero secrets, secret versions); then values are evaluated.
//!    Secrecy propagates: a value with any secret part is a secret, delivered as pieces.
//! 4. Predefined `EVER_ONE_*` values and `PORT` (decision 13), limits (decision 6), the hash.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError, WorkspaceId};
use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};
use ever_one_project_registry_api::ProjectRef;
use ever_one_resources_api::kinds::{EnvCtx, OutputValue};
use ever_one_resources_api::model::EnvironmentKind;
use ever_one_resources_api::slots::ResourceInfo;
use ever_one_resources_api::{ResourcePlace, out_of_reach};
use ever_one_secrets_api::config::{
    self, MAX_DEPTH, MAX_RESOLVED_BYTES, MAX_RESOLVED_VARIABLES, Materialized, Phase, Reference,
    ResolveConfig, ResolveRequest, ResolvedConfig, ResolvedFile, ResolvedVar, Scope, SecretsPage,
    Segment, Source, Template, VarScope, VariableKind, WorkspaceSecrets,
};
use ever_one_secrets_api::{
    SLOT_ENVIRONMENT, SecretTarget, SecretValue, SecretsError, VersionFound, VersionRead,
};

use crate::files::{FileSpec, MAX_FILES_BYTES, MAX_PLAIN_FILE_BYTES};
use crate::vars::{self, Variable};
use crate::{Deps, TEAM, effective};

/// The resolver the plugin installs.
pub(crate) struct Resolver(pub(crate) Deps);

/// Where a variable reference lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Own,
    Environment,
    ProjectNarrowed,
    Project,
    WorkspaceNarrowed,
    Workspace,
}

/// A Zero project or team secret a reference may name (decision 2).
#[derive(Debug, Clone)]
struct ZeroSecret {
    backend: String,
    readable: bool,
    address: String,
}

/// The facts fetched before evaluation.
#[derive(Default)]
struct Facts {
    /// `db.url` → its value, or why there is none.
    outputs: BTreeMap<(String, String), Result<OutputValue, String>>,
    /// `project:p/api.url` → its value, or why there is none.
    project_outputs: BTreeMap<(String, String, String), Result<String, String>>,
    /// Zero secrets by name: the project's and the team's.
    zero_project: BTreeMap<String, ZeroSecret>,
    zero_team: BTreeMap<String, ZeroSecret>,
    /// A secret variable's current version, by variable id.
    versions: BTreeMap<String, Option<String>>,
    /// `ext:binding/path#key` → what it pins, or why it cannot be used here.
    externals: BTreeMap<Reference, Result<SecretAddress, String>>,
}

struct Evaluated {
    pieces: Vec<SecretPiece>,
}

/// The pieces with adjacent text joined; empty text dropped.
fn tidy(pieces: Vec<SecretPiece>) -> Vec<SecretPiece> {
    let mut out: Vec<SecretPiece> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        match (out.last_mut(), piece) {
            (_, SecretPiece::Text(t)) if t.is_empty() => {}
            (Some(SecretPiece::Text(last)), SecretPiece::Text(t)) => last.push_str(&t),
            (_, p) => out.push(p),
        }
    }
    out
}

fn is_secret(pieces: &[SecretPiece]) -> bool {
    pieces.iter().any(|p| matches!(p, SecretPiece::Secret(_)))
}

/// What a secret piece counts toward the size limits (decision 6). Its real size is unknown
/// without reading it, and a resolution never reads a value: 1 KiB keeps the 1,000-variable and
/// the 1 MiB limits consistent (the real size is checked where values are read, at the lease).
const SECRET_PIECE_BYTES: usize = 1024;

/// The size pieces count toward the limits.
fn size_of(pieces: &[SecretPiece]) -> usize {
    pieces
        .iter()
        .map(|p| match p {
            SecretPiece::Text(t) => t.len(),
            SecretPiece::Secret(_) => SECRET_PIECE_BYTES,
        })
        .sum()
}

/// The most every evaluated value may hold together: a value within the limit holds at most the
/// limit at each of its [`MAX_DEPTH`] levels of references.
const MAX_EXPANDED_BYTES: usize = MAX_DEPTH * MAX_RESOLVED_BYTES;

/// Whether a variable is a plain file whose content expands `${{ }}` (decision 17).
fn renders(v: &Variable) -> bool {
    v.kind == VariableKind::File
        && v.file
            .as_ref()
            .is_some_and(|f| FileSpec::renders(f) && !FileSpec::is_secret(f))
}

/// The key an external variable names (decision 19), as the reference it stands for.
fn external_reference(v: &Variable) -> Option<Reference> {
    let external = v.external.as_ref()?;
    let text = |field: &str| external.get(field).and_then(serde_json::Value::as_str);
    Some(Reference::External {
        binding: text("binding")?.to_owned(),
        path: text("path").unwrap_or_default().to_owned(),
        key: text("key")?.to_owned(),
    })
}

fn text_of(pieces: &[SecretPiece]) -> String {
    pieces
        .iter()
        .filter_map(|p| match p {
            SecretPiece::Text(t) => Some(t.as_str()),
            SecretPiece::Secret(_) => None,
        })
        .collect()
}

/// The resolution's working state.
struct Walk<'a> {
    deps: &'a Deps,
    request: &'a ResolveRequest,
    layers: BTreeMap<Layer, BTreeMap<String, Variable>>,
    templates: BTreeMap<String, Result<Template, String>>,
    facts: Facts,
    memo: BTreeMap<String, Option<Evaluated>>,
    /// The bytes every evaluated value holds together (bounded: [`MAX_EXPANDED_BYTES`]).
    expanded: usize,
    problems: Vec<String>,
}

impl Walk<'_> {
    fn template(&mut self, v: &Variable) -> Result<Template, String> {
        if let Some(t) = self.templates.get(&v.id) {
            return t.clone();
        }
        let parsed = match v.plain_value(&self.deps.sealer) {
            Err(e) => Err(e.to_string()),
            Ok(text) => {
                let text = text.unwrap_or_default();
                // A file's content is text unless it renders.
                if v.literal || (v.kind == VariableKind::File && !renders(v)) {
                    Ok(Template::literal(&text))
                } else {
                    config::parse(&text).map_err(|e| format!("`{}`: {e}", v.name))
                }
            }
        };
        self.templates.insert(v.id.clone(), parsed.clone());
        parsed
    }

    /// The variable a `scope.NAME` reference names, by precedence within the scope.
    fn lookup(&self, scope: VarScope, name: &str) -> Option<&Variable> {
        let layers: &[Layer] = match scope {
            VarScope::Own => &[Layer::Own],
            VarScope::Environment => &[Layer::Environment],
            VarScope::Project => &[Layer::ProjectNarrowed, Layer::Project],
            VarScope::Workspace => &[Layer::WorkspaceNarrowed, Layer::Workspace],
        };
        layers
            .iter()
            .find_map(|l| self.layers.get(l).and_then(|m| m.get(name)))
    }

    /// Every variable reachable from `roots` through references, and every outside reference
    /// they make (sync: references between variables need no I/O).
    fn reach(&mut self, roots: &[Variable]) -> (Vec<Variable>, BTreeSet<Reference>) {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<Variable> = roots.to_vec();
        let mut reached = Vec::new();
        let mut outside = BTreeSet::new();
        while let Some(v) = stack.pop() {
            if !seen.insert(v.id.clone()) {
                continue;
            }
            if (matches!(v.kind, VariableKind::Plain | VariableKind::Reference) || renders(&v))
                && let Ok(t) = self.template(&v)
            {
                for r in t.references() {
                    match r {
                        Reference::Variable { scope, name } => {
                            if let Some(next) = self.lookup(*scope, name) {
                                // A value may name one variable thousands of times: one copy.
                                if !seen.contains(&next.id) {
                                    stack.push(next.clone());
                                }
                            } else if matches!(scope, VarScope::Project | VarScope::Workspace) {
                                outside.insert(r.clone());
                            }
                        }
                        other => {
                            outside.insert(other.clone());
                        }
                    }
                }
            }
            if v.kind == VariableKind::External
                && let Some(r) = external_reference(&v)
            {
                outside.insert(r);
            }
            reached.push(v);
        }
        (reached, outside)
    }

    fn evaluate(&mut self, v: &Variable, stack: &mut Vec<String>) -> Option<Vec<SecretPiece>> {
        if let Some(done) = self.memo.get(&v.id) {
            return done.as_ref().map(|e| e.pieces.clone());
        }
        if let Some(at) = stack.iter().position(|n| n == &v.id) {
            let names: Vec<String> = stack[at..]
                .iter()
                .filter_map(|id| self.name_of(id))
                .chain(std::iter::once(v.name.clone()))
                .collect();
            self.problems
                .push(format!("a reference cycle: {}", names.join(" → ")));
            return None;
        }
        if stack.len() >= MAX_DEPTH {
            self.problems.push(format!(
                "`{}` is more than {MAX_DEPTH} references deep",
                v.name
            ));
            return None;
        }
        stack.push(v.id.clone());
        let mut result = self.evaluate_inner(v, stack);
        stack.pop();
        if let Some(pieces) = &result {
            self.expanded = self.expanded.saturating_add(size_of(pieces));
            if self.expanded > MAX_EXPANDED_BYTES {
                self.too_large(v, MAX_RESOLVED_BYTES);
                result = None;
            }
        }
        self.memo.insert(
            v.id.clone(),
            result.as_ref().map(|p| Evaluated { pieces: p.clone() }),
        );
        result
    }

    /// Refuses a value that expands past its limit (decisions 6, 17), once per variable.
    fn too_large(&mut self, v: &Variable, limit: usize) {
        let problem = format!(
            "configuration-too-large: `{}` expands to more than {limit} bytes",
            v.name
        );
        if !self.problems.contains(&problem) {
            self.problems.push(problem);
        }
    }

    fn name_of(&self, id: &str) -> Option<String> {
        self.layers
            .values()
            .flat_map(BTreeMap::values)
            .find(|v| v.id == id)
            .map(|v| v.name.clone())
    }

    fn slot_address(&self, v: &Variable) -> Option<SecretAddress> {
        let backend = v.backend.clone()?;
        let target = SecretTarget {
            workspace: self.request.workspace,
            project: None,
            actor: None,
            slot: Some(v.id.clone()),
        };
        Some(SecretAddress {
            backend,
            address: target.address(SLOT_ENVIRONMENT, &v.name),
            // What the row says its value's version is; a row written before it knew asks the
            // backend (the facts).
            version: v
                .value_version
                .clone()
                .or_else(|| self.facts.versions.get(&v.id).cloned().flatten()),
        })
    }

    fn evaluate_inner(
        &mut self,
        v: &Variable,
        stack: &mut Vec<String>,
    ) -> Option<Vec<SecretPiece>> {
        match v.kind {
            VariableKind::Secret | VariableKind::Generated => {
                if let Some(address) = self.slot_address(v) {
                    Some(vec![SecretPiece::Secret(address)])
                } else if v.required {
                    // No value yet: the required check names it.
                    Some(Vec::new())
                } else {
                    self.problems.push(format!("`{}` has no value", v.name));
                    None
                }
            }
            VariableKind::External => {
                let Some(r) = external_reference(v) else {
                    self.problems
                        .push(format!("`{}` names no external key", v.name));
                    return None;
                };
                self.external(v, &r)
            }
            VariableKind::File => {
                self.problems.push(format!(
                    "`{}` is a file and cannot be used as a value",
                    v.name
                ));
                None
            }
            VariableKind::Plain | VariableKind::Reference => {
                self.expand(v, stack, MAX_RESOLVED_BYTES)
            }
        }
    }

    /// A value's text (or a rendered file's content) with its references expanded; refused past
    /// `limit`.
    fn expand(
        &mut self,
        v: &Variable,
        stack: &mut Vec<String>,
        limit: usize,
    ) -> Option<Vec<SecretPiece>> {
        let template = match self.template(v) {
            Ok(t) => t,
            Err(why) => {
                self.problems.push(why);
                return None;
            }
        };
        let mut pieces = Vec::new();
        let mut size = 0usize;
        let mut ok = true;
        for segment in template.segments() {
            match segment {
                Segment::Text(t) => {
                    size = size.saturating_add(t.len());
                    pieces.push(SecretPiece::Text(t.clone()));
                }
                Segment::Ref(r) => match self.reference(v, r, stack) {
                    Some(mut p) => {
                        size = size.saturating_add(size_of(&p));
                        pieces.append(&mut p);
                    }
                    None => ok = false,
                },
            }
            // Checked as it grows: a value of a few kilobytes may name a large one thousands of
            // times, at every level (the limit bounds the work too).
            if size > limit {
                self.too_large(v, limit);
                return None;
            }
        }
        ok.then(|| tidy(pieces))
    }

    fn reference(
        &mut self,
        from: &Variable,
        r: &Reference,
        stack: &mut Vec<String>,
    ) -> Option<Vec<SecretPiece>> {
        match r {
            Reference::Variable { scope, name } => {
                if let Some(target) = self.lookup(*scope, name).cloned() {
                    if !target.phase.reaches(self.request.phase) {
                        self.problems.push(format!(
                            "`{}` reads `{r}`, a {}-phase variable",
                            from.name,
                            target.phase.as_str()
                        ));
                        return None;
                    }
                    let pieces = self.evaluate(&target, stack)?;
                    // Decisions 7 and 9: a required variable without a value refuses the
                    // release wherever it is read; it never expands to empty.
                    if target.required && pieces.is_empty() {
                        let problem = format!("`{}` is required and has no value", target.name);
                        if !self.problems.contains(&problem) {
                            self.problems.push(problem);
                        }
                        return None;
                    }
                    return Some(pieces);
                }
                let zero = match scope {
                    VarScope::Project => self.facts.zero_project.get(name),
                    VarScope::Workspace => self.facts.zero_team.get(name),
                    VarScope::Own | VarScope::Environment => None,
                };
                if let Some(z) = zero {
                    if !z.readable {
                        self.problems.push(format!(
                            "`{r}` lives in the `{}` backend, which cannot give values back",
                            z.backend
                        ));
                        return None;
                    }
                    return Some(vec![SecretPiece::Secret(SecretAddress {
                        backend: z.backend.clone(),
                        address: z.address.clone(),
                        version: None,
                    })]);
                }
                self.problems.push(unknown_variable(from, r));
                None
            }
            Reference::Output { resource, output } => {
                match self.facts.outputs.get(&(resource.clone(), output.clone())) {
                    Some(Ok(OutputValue::Plain(text))) => {
                        Some(vec![SecretPiece::Text(text.clone())])
                    }
                    Some(Ok(OutputValue::Secret(address))) => {
                        Some(vec![SecretPiece::Secret(address.clone())])
                    }
                    Some(Err(why)) => {
                        self.problems.push(format!("`{}`: {why}", from.name));
                        None
                    }
                    None => {
                        self.problems
                            .push(format!("`{}`: `{r}` was not looked up", from.name));
                        None
                    }
                }
            }
            Reference::ProjectOutput {
                project,
                resource,
                output,
            } => match self.facts.project_outputs.get(&(
                project.clone(),
                resource.clone(),
                output.clone(),
            )) {
                Some(Ok(text)) => Some(vec![SecretPiece::Text(text.clone())]),
                Some(Err(why)) => {
                    self.problems.push(format!("`{}`: {why}", from.name));
                    None
                }
                None => {
                    self.problems
                        .push(format!("`{}`: `{r}` was not looked up", from.name));
                    None
                }
            },
            Reference::External { .. } => self.external(from, r),
        }
    }

    /// A key of a bound secret manager: always a secret, pinned at the version last seen.
    fn external(&mut self, from: &Variable, r: &Reference) -> Option<Vec<SecretPiece>> {
        match self.facts.externals.get(r) {
            Some(Ok(address)) => Some(vec![SecretPiece::Secret(address.clone())]),
            Some(Err(why)) => {
                self.problems.push(format!("`{}`: {why}", from.name));
                None
            }
            None => {
                self.problems
                    .push(format!("`{}`: `{r}` was not looked up", from.name));
                None
            }
        }
    }
}

fn unknown_variable(from: &Variable, r: &Reference) -> String {
    format!("`{}` reads `{r}`, which is not set here", from.name)
}

impl Resolver {
    async fn zero_secrets(
        &self,
        workspace: WorkspaceId,
        project: Option<&ProjectRef>,
        environment: &str,
    ) -> Result<BTreeMap<String, ZeroSecret>, OneError> {
        let selection = effective(&self.0.pool, workspace, project).await?;
        let Some(backend) = self.0.backends.get(&selection.backend) else {
            return Ok(BTreeMap::new());
        };
        let target = SecretTarget {
            workspace,
            project: project.cloned(),
            actor: None,
            slot: None,
        };
        let listed = match backend.list(&target, Some(environment)).await {
            Ok(listed) => listed,
            // A backend without its credential has nothing to offer: the reference is unknown.
            Err(SecretsError::TokenUnavailable(_) | SecretsError::Unsupported(_)) => Vec::new(),
            Err(SecretsError::Other(e)) => return Err(e),
        };
        Ok(listed
            .into_iter()
            .filter(|m| m.environment == environment)
            .map(|m| {
                (
                    m.name.clone(),
                    ZeroSecret {
                        backend: selection.backend.clone(),
                        readable: backend.readable(),
                        address: target.address(environment, &m.name),
                    },
                )
            })
            .collect())
    }

    /// Output `output` of `resource`, for a consumer at `consumer` (`None`: not placed, or where
    /// is unknown).
    async fn output_of(
        &self,
        workspace: WorkspaceId,
        resource: &ResourceInfo,
        output: &str,
        consumer: Option<&ResourcePlace>,
    ) -> Result<OutputValue, String> {
        let Some(kind) = self.0.kinds.get(&resource.kind) else {
            return Err(format!("`{}` is of an unknown kind", resource.name));
        };
        let Some(decl) = kind.outputs.iter().find(|d| d.name == output) else {
            return Err(format!(
                "`{}` (kind `{}`) has no output `{output}`",
                resource.name, resource.kind
            ));
        };
        // Spec 035 / H14: where it answers on a cluster, as the release's outputs name it.
        let place = self
            .0
            .namespaces
            .place(workspace, &resource.id)
            .await
            .map_err(|e| {
                format!(
                    "where `{}` answers on its cluster is unknown now: {e}",
                    resource.name
                )
            })?;
        // An address inside a cluster namespace reaches only consumers in it.
        if self.0.kinds.is_address_output(&resource.kind, output)
            && let Some(why) = place
                .as_ref()
                .and_then(|at| out_of_reach(&resource.name, output, at, consumer))
        {
            return Err(why);
        }
        let namespace = place.and_then(|p| p.cluster_namespace);
        let cx = EnvCtx {
            workspace,
            project_id: &resource.project_id,
            environment: &resource.environment_name,
            environment_kind: resource.environment_kind,
            resource: &resource.name,
            cluster_namespace: namespace.as_deref(),
        };
        let values = self
            .0
            .kinds
            .output_values(&resource.kind, &resource.spec, &cx);
        match values.get(decl.name) {
            Some(v) => Ok(v.clone()),
            None => Err(format!("`{}.{output}` has no value yet", resource.name)),
        }
    }

    async fn project_output(
        &self,
        request: &ResolveRequest,
        here: &ResourceInfo,
        consumer: Option<&ResourcePlace>,
        project: &str,
        resource: &str,
        output: &str,
    ) -> Result<Result<String, String>, OneError> {
        let missing = || Err(format!("no project `{project}`"));
        // Decision 11: the caller must be able to read the other project's resources; a caller
        // who may not is told what a caller would be told about a project that does not exist.
        if let Some(principal) = &request.principal {
            match self
                .0
                .tenancy
                .authorize(principal, request.workspace, "resources:read")
                .await
            {
                Ok(()) => {}
                Err(OneError::Forbidden(_) | OneError::NotFound(_)) => return Ok(missing()),
                Err(e) => return Err(e),
            }
        }
        let other = match self.0.projects.resolve(request.workspace, project).await {
            Ok(p) => p,
            Err(OneError::NotFound(_)) => return Ok(missing()),
            Err(e) => return Err(e),
        };
        let Some(env) = self
            .0
            .catalog
            .environment_named(request.workspace, &other.id, &here.environment_name)
            .await?
        else {
            return Ok(Err(format!(
                "project `{project}` has no environment `{}`",
                here.environment_name
            )));
        };
        let Some(target) = self
            .0
            .catalog
            .resource_named(request.workspace, &env.id, resource)
            .await?
        else {
            return Ok(Err(format!(
                "project `{project}` has no resource `{resource}` in `{}`",
                env.name
            )));
        };
        if let Some(kind) = self.0.kinds.get(&target.kind)
            && kind.outputs.iter().any(|d| d.name == output && d.secret)
        {
            return Ok(Err(format!(
                "`{resource}.{output}` is a secret output: secret outputs do not cross projects"
            )));
        }
        Ok(
            match self
                .output_of(request.workspace, &target, output, consumer)
                .await
            {
                Ok(OutputValue::Plain(text)) => Ok(text),
                Ok(OutputValue::Secret(_)) => Err(format!(
                    "`{resource}.{output}` is a secret output: secret outputs do not cross projects"
                )),
                Err(why) => Err(why),
            },
        )
    }

    /// Where `resource` runs, which an address output must reach (spec 035 / H14); read only
    /// when `outside` names another resource's output. A place that cannot be read refuses
    /// nothing: the resource's own rollout fails first.
    async fn consumer_place(
        &self,
        request: &ResolveRequest,
        resource: &ResourceInfo,
        outside: &BTreeSet<Reference>,
    ) -> Option<ResourcePlace> {
        if !outside.iter().any(|r| {
            matches!(
                r,
                Reference::Output { .. } | Reference::ProjectOutput { .. }
            )
        }) {
            return None;
        }
        self.0
            .namespaces
            .place(request.workspace, &resource.id)
            .await
            .ok()
            .flatten()
    }

    /// Everything the walk needs from outside, fetched once.
    async fn facts(
        &self,
        request: &ResolveRequest,
        resource: &ResourceInfo,
        project: &ProjectRef,
        reached: &[Variable],
        outside: &BTreeSet<Reference>,
    ) -> Result<Facts, OneError> {
        let mut facts = Facts::default();
        let mut wants_zero = (false, false);
        let consumer = self.consumer_place(request, resource, outside).await;
        for r in outside {
            match r {
                Reference::Variable { scope, .. } => match scope {
                    VarScope::Project => wants_zero.0 = true,
                    VarScope::Workspace => wants_zero.1 = true,
                    VarScope::Own | VarScope::Environment => {}
                },
                Reference::Output {
                    resource: name,
                    output,
                } => {
                    let value = match self
                        .0
                        .catalog
                        .resource_named_at(
                            request.workspace,
                            &resource.environment_id,
                            name,
                            &resource.ref_key,
                        )
                        .await?
                    {
                        Some(other) => {
                            self.output_of(request.workspace, &other, output, consumer.as_ref())
                                .await
                        }
                        None => Err(format!(
                            "no resource `{name}` in `{}`",
                            resource.environment_name
                        )),
                    };
                    facts.outputs.insert((name.clone(), output.clone()), value);
                }
                Reference::ProjectOutput {
                    project: slug,
                    resource: name,
                    output,
                } => {
                    let value = self
                        .project_output(request, resource, consumer.as_ref(), slug, name, output)
                        .await?;
                    facts
                        .project_outputs
                        .insert((slug.clone(), name.clone(), output.clone()), value);
                }
                Reference::External { binding, path, key } => {
                    let pinned = crate::external::pin(
                        &self.0,
                        request.workspace,
                        resource,
                        binding,
                        path,
                        key,
                    )
                    .await?;
                    facts.externals.insert(r.clone(), pinned);
                }
            }
        }
        if wants_zero.0 {
            facts.zero_project = self
                .zero_secrets(request.workspace, Some(project), &resource.environment_name)
                .await?;
        }
        if wants_zero.1 {
            facts.zero_team = self
                .zero_secrets(request.workspace, None, &resource.environment_name)
                .await?;
        }
        for v in reached {
            if v.secret_by_kind()
                && v.kind != VariableKind::External
                && v.value_version.is_none()
                && let Some(backend) = v.backend.as_deref().and_then(|b| self.0.backends.get(b))
            {
                let target = SecretTarget {
                    workspace: request.workspace,
                    project: None,
                    actor: None,
                    slot: Some(v.id.clone()),
                };
                let version = backend
                    .current_version(&target, SLOT_ENVIRONMENT, &v.name)
                    .await
                    .map_err(|e| match e {
                        SecretsError::Other(e) => e,
                        other => OneError::invalid(other.to_string()),
                    })?;
                facts.versions.insert(v.id.clone(), version);
            }
        }
        Ok(facts)
    }

    fn predefined(
        &self,
        request: &ResolveRequest,
        resource: &ResourceInfo,
        project: &ProjectRef,
        user: &BTreeMap<String, ResolvedVar>,
    ) -> Vec<(String, String)> {
        let release = &request.release;
        let mut out: Vec<(String, Option<String>)> = Vec::new();
        match request.phase {
            Phase::Build => {
                out.push(("EVER_ONE_GIT_SHA".into(), release.git_sha.clone()));
                out.push(("EVER_ONE_GIT_REF".into(), release.git_ref.clone()));
                out.push(("EVER_ONE_BUILD".into(), release.build_id.clone()));
            }
            Phase::Runtime => {
                let cx = EnvCtx {
                    workspace: request.workspace,
                    project_id: &resource.project_id,
                    environment: &resource.environment_name,
                    environment_kind: resource.environment_kind,
                    resource: &resource.name,
                    // Spec 035 / H14: the only kind whose outputs a namespace changes is a
                    // database, which an operator runs on a cluster (no runtime variables there).
                    cluster_namespace: None,
                };
                let outputs = self
                    .0
                    .kinds
                    .output_values(&resource.kind, &resource.spec, &cx);
                let plain = |name: &str| match outputs.get(name) {
                    Some(OutputValue::Plain(text)) => Some(text.clone()),
                    _ => None,
                };
                out.push(("EVER_ONE_PROJECT".into(), Some(project.slug.clone())));
                out.push((
                    "EVER_ONE_ENVIRONMENT".into(),
                    Some(resource.environment_name.clone()),
                ));
                out.push(("EVER_ONE_RESOURCE".into(), Some(resource.name.clone())));
                out.push(("EVER_ONE_PROCESS".into(), request.process.clone()));
                out.push(("EVER_ONE_RELEASE".into(), release.release_id.clone()));
                out.push(("EVER_ONE_DEPLOYMENT".into(), release.deployment_id.clone()));
                out.push(("EVER_ONE_GIT_SHA".into(), release.git_sha.clone()));
                out.push(("EVER_ONE_GIT_REF".into(), release.git_ref.clone()));
                out.push(("EVER_ONE_URL".into(), plain("url")));
                out.push(("EVER_ONE_HOST".into(), plain("host")));
                out.push(("EVER_ONE_INTERNAL_HOST".into(), plain("internal_host")));
                if resource.environment_kind == EnvironmentKind::Preview {
                    out.push(("EVER_ONE_PREVIEW_REF".into(), release.preview_ref.clone()));
                    out.push((
                        "EVER_ONE_PULL_REQUEST".into(),
                        release.pull_request.map(|n| n.to_string()),
                    ));
                }
                // The first HTTP port, unless the person set `PORT` (decision 13).
                if !user.contains_key("PORT") {
                    out.push(("PORT".into(), plain("port")));
                }
            }
        }
        out.into_iter()
            .filter_map(|(name, value)| value.map(|v| (name, v)))
            .collect()
    }
}

/// The injected set (decision 5), highest precedence first: resource and environment variables
/// always, shared ones only with `inherit`; files are mounted, not injected; a variable whose
/// phase does not reach `phase` is not a candidate.
fn choose(
    layers: &BTreeMap<Layer, BTreeMap<String, Variable>>,
    phase: Phase,
) -> BTreeMap<String, (Layer, Variable)> {
    let mut chosen: BTreeMap<String, (Layer, Variable)> = BTreeMap::new();
    for (layer, vars) in layers {
        let shared = matches!(
            layer,
            Layer::ProjectNarrowed | Layer::Project | Layer::WorkspaceNarrowed | Layer::Workspace
        );
        for v in vars.values() {
            if (shared && !v.inherit) || v.kind == VariableKind::File || !v.phase.reaches(phase) {
                continue;
            }
            chosen
                .entry(v.name.clone())
                .or_insert_with(|| (*layer, v.clone()));
        }
    }
    chosen
}

/// The mounted files (decision 17), by the same precedence as the injected set: the most
/// specific scope wins per name, shared ones only with `inherit`.
fn choose_files(
    layers: &BTreeMap<Layer, BTreeMap<String, Variable>>,
    phase: Phase,
) -> BTreeMap<String, (Layer, Variable)> {
    let mut chosen: BTreeMap<String, (Layer, Variable)> = BTreeMap::new();
    for (layer, vars) in layers {
        let shared = matches!(
            layer,
            Layer::ProjectNarrowed | Layer::Project | Layer::WorkspaceNarrowed | Layer::Workspace
        );
        for v in vars.values() {
            if v.kind != VariableKind::File || (shared && !v.inherit) || !v.phase.reaches(phase) {
                continue;
            }
            chosen
                .entry(v.name.clone())
                .or_insert_with(|| (*layer, v.clone()));
        }
    }
    chosen
}

fn layer_scope(layer: Layer) -> Scope {
    match layer {
        Layer::Own => Scope::Resource,
        Layer::Environment => Scope::Environment,
        Layer::ProjectNarrowed | Layer::Project => Scope::Project,
        Layer::WorkspaceNarrowed | Layer::Workspace => Scope::Workspace,
    }
}

fn layer_of(v: &Variable) -> Layer {
    match (v.place.scope, v.place.environment_name.is_some()) {
        (Scope::Resource, _) => Layer::Own,
        (Scope::Environment, _) => Layer::Environment,
        (Scope::Project, true) => Layer::ProjectNarrowed,
        (Scope::Project, false) => Layer::Project,
        (Scope::Workspace, true) => Layer::WorkspaceNarrowed,
        (Scope::Workspace, false) => Layer::Workspace,
    }
}

/// The problem a required secret makes for an untrusted preview (spec 033 / H12 decision 11).
fn untrusted_secret(name: &str) -> String {
    format!(
        "untrusted-secret: `{name}` is required and secret, and an untrusted preview gets no \
         secrets (a member can push the change to a branch of the repository instead)"
    )
}

#[async_trait]
impl ResolveConfig for Resolver {
    #[allow(
        clippy::too_many_lines,
        reason = "the algorithm's steps read best in order, in one place"
    )]
    async fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
        let resource = self
            .0
            .catalog
            .resource(request.workspace, &request.resource_id)
            .await?
            .ok_or_else(|| OneError::not_found("no such resource"))?;
        let project = self.0.projects.by_id(&resource.project_id).await?;
        let mut conn = self.0.pool.acquire().await.map_err(vars::pg)?;
        let rows = vars::candidates(
            &mut conn,
            request.workspace,
            &resource.project_id,
            &resource.environment_id,
            &resource.environment_name,
            &resource.id,
        )
        .await?;
        let settings = vars::settings(&mut conn, &resource.id)
            .await?
            .unwrap_or_else(|| crate::ops::default_settings(&resource));
        drop(conn);

        let mut layers: BTreeMap<Layer, BTreeMap<String, Variable>> = BTreeMap::new();
        for v in rows {
            layers
                .entry(layer_of(&v))
                .or_default()
                .insert(v.name.clone(), v);
        }
        let chosen = choose(&layers, request.phase);
        let chosen_files = choose_files(&layers, request.phase);
        let mut walk = Walk {
            deps: &self.0,
            request,
            layers,
            templates: BTreeMap::new(),
            facts: Facts::default(),
            memo: BTreeMap::new(),
            expanded: 0,
            problems: Vec::new(),
        };
        let roots: Vec<Variable> = chosen
            .values()
            .chain(chosen_files.values())
            .map(|(_, v)| v.clone())
            .collect();
        let (reached, outside) = walk.reach(&roots);
        walk.facts = self
            .facts(request, &resource, &project, &reached, &outside)
            .await?;

        let mut user: BTreeMap<String, ResolvedVar> = BTreeMap::new();
        for (name, (layer, v)) in &chosen {
            let mut stack = Vec::new();
            let Some(pieces) = walk.evaluate(v, &mut stack) else {
                continue;
            };
            if v.required && pieces.is_empty() {
                walk.problems
                    .push(format!("`{name}` is required and has no value"));
                continue;
            }
            let via = match walk.template(v) {
                Ok(t) if matches!(v.kind, VariableKind::Plain | VariableKind::Reference) => {
                    t.references().map(ToString::to_string).collect()
                }
                _ => Vec::new(),
            };
            let source = Source {
                scope: layer_scope(*layer).as_str().to_owned(),
                environment_name: v.place.environment_name.clone(),
                variable_id: Some(v.id.clone()),
                kind: Some(v.kind),
                via,
            };
            if resource.untrusted && is_secret(&pieces) {
                // Spec 033 / H12 decision 11: an untrusted preview's code reads no secret, at build
                // or at run time; one it cannot do without fails it by name.
                if v.required {
                    walk.problems.push(untrusted_secret(name));
                }
                continue;
            }
            let var = if is_secret(&pieces) {
                ResolvedVar {
                    name: name.clone(),
                    value: None,
                    secret: pieces,
                    source,
                }
            } else {
                ResolvedVar {
                    name: name.clone(),
                    value: Some(text_of(&pieces)),
                    secret: Vec::new(),
                    source,
                }
            };
            user.insert(name.clone(), var);
        }
        // Files (decision 17) are mounted, never injected. A plain file may render `${{ }}` and
        // is then as secret as what it reads; a secret file's content stays in its backend.
        let mut files: Vec<ResolvedFile> = Vec::new();
        let mut files_bytes = 0usize;
        for (name, (layer, v)) in &chosen_files {
            let spec = match v.file.as_ref().map(FileSpec::parse) {
                Some(Ok(spec)) => spec,
                Some(Err(e)) => {
                    walk.problems.push(format!("`{name}`: {e}"));
                    continue;
                }
                None => {
                    walk.problems
                        .push(format!("`{name}` is a file without its mount"));
                    continue;
                }
            };
            let pieces = if spec.secret {
                let Some(address) = walk.slot_address(v) else {
                    walk.problems.push(format!("`{name}` has no content"));
                    continue;
                };
                vec![SecretPiece::Secret(address)]
            } else {
                let mut stack = vec![v.id.clone()];
                let Some(pieces) = walk.expand(v, &mut stack, MAX_PLAIN_FILE_BYTES) else {
                    continue;
                };
                pieces
            };
            let secret = is_secret(&pieces);
            if resource.untrusted && secret {
                if v.required {
                    walk.problems.push(untrusted_secret(name));
                }
                continue;
            }
            files_bytes = files_bytes.saturating_add(size_of(&pieces));
            files.push(ResolvedFile {
                name: name.clone(),
                mount_path: spec.mount_path,
                mode: spec.mode,
                uid: spec.uid,
                gid: spec.gid,
                content: (!secret).then(|| text_of(&pieces)),
                secret: if secret { pieces } else { Vec::new() },
                source: Source {
                    scope: layer_scope(*layer).as_str().to_owned(),
                    environment_name: v.place.environment_name.clone(),
                    variable_id: Some(v.id.clone()),
                    kind: Some(v.kind),
                    via: Vec::new(),
                },
            });
        }
        files.sort_by(|a, b| {
            a.mount_path
                .cmp(&b.mount_path)
                .then_with(|| a.name.cmp(&b.name))
        });
        for pair in files.windows(2) {
            if let [a, b] = pair
                && a.mount_path == b.mount_path
            {
                walk.problems.push(format!(
                    "`{}` and `{}` are both mounted at `{}`",
                    a.name, b.name, a.mount_path
                ));
            }
        }
        if files_bytes > MAX_FILES_BYTES {
            walk.problems.push(format!(
                "configuration-too-large: the files hold {files_bytes} bytes (at most \
                 {MAX_FILES_BYTES})"
            ));
        }
        // A preview never reads a value scoped to another environment (decision 7): name the
        // environment a missing shared value is narrowed to, so the refusal says why.
        let mut problems = std::mem::take(&mut walk.problems);
        drop(walk);
        if !problems.is_empty() {
            let mut conn = self.0.pool.acquire().await.map_err(vars::pg)?;
            for p in &mut problems {
                for (scope, project_id) in [
                    (Scope::Project, Some(resource.project_id.as_str())),
                    (Scope::Workspace, None),
                ] {
                    let marker = format!("reads `{}.", scope.as_str());
                    let Some(start) = p.find(&marker) else {
                        continue;
                    };
                    let rest = &p[start + marker.len()..];
                    let name = rest.split('`').next().unwrap_or_default().to_owned();
                    let elsewhere = vars::narrowed_elsewhere(
                        &mut conn,
                        request.workspace,
                        scope,
                        project_id,
                        &name,
                    )
                    .await?;
                    if !elsewhere.is_empty() {
                        let _ = write!(
                            p,
                            " (it is scoped to {}; a `{}` resource cannot read it)",
                            elsewhere
                                .iter()
                                .map(|e| format!("`{e}`"))
                                .collect::<Vec<_>>()
                                .join(", "),
                            resource.environment_name
                        );
                    }
                }
            }
            return Err(OneError::invalid(format!(
                "configuration-unresolved: {}",
                problems.join("; ")
            )));
        }

        let mut env: Vec<ResolvedVar> = user.values().cloned().collect();
        if settings.predefined {
            for (name, value) in self.predefined(request, &resource, &project, &user) {
                env.push(ResolvedVar {
                    name,
                    value: Some(value),
                    secret: Vec::new(),
                    source: Source {
                        scope: "predefined".into(),
                        environment_name: None,
                        variable_id: None,
                        kind: None,
                        via: Vec::new(),
                    },
                });
            }
        }
        env.sort_by(|a, b| a.name.cmp(&b.name));
        // Limits (decision 6): count and size of what one process receives.
        if env.len() > MAX_RESOLVED_VARIABLES {
            return Err(OneError::invalid(format!(
                "configuration-too-large: {} variables (at most {MAX_RESOLVED_VARIABLES})",
                env.len()
            )));
        }
        let size = |v: &ResolvedVar| {
            v.name.len() + v.value.as_ref().map_or(0, String::len) + size_of(&v.secret)
        };
        let total: usize = env.iter().map(size).sum();
        if total > MAX_RESOLVED_BYTES {
            let mut largest: Vec<&ResolvedVar> = env.iter().collect();
            largest.sort_by_key(|v| std::cmp::Reverse(size(v)));
            return Err(OneError::invalid(format!(
                "configuration-too-large: {total} bytes (at most {MAX_RESOLVED_BYTES}); largest: {}",
                largest
                    .iter()
                    .take(5)
                    .map(|v| v.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let config_hash = config::config_hash(&env, &files);
        Ok(ResolvedConfig {
            env,
            files,
            config_hash,
        })
    }

    async fn materialize(
        &self,
        workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<SecretValue, OneError> {
        Ok(self.materialize_reporting(workspace, pieces).await?.value)
    }

    async fn materialize_reporting(
        &self,
        workspace: WorkspaceId,
        pieces: &[SecretPiece],
    ) -> Result<Materialized, OneError> {
        let mut out = String::new();
        let mut expired = Vec::new();
        for piece in pieces {
            match piece {
                SecretPiece::Text(t) => out.push_str(t),
                SecretPiece::Secret(address) => {
                    let (value, was_expired) = self.fetch(workspace, address).await?;
                    if was_expired {
                        expired.push(address.clone());
                    }
                    out.push_str(value.expose());
                }
            }
        }
        Ok(Materialized {
            value: SecretValue::new(out),
            expired,
        })
    }

    async fn workspace_secrets(
        &self,
        workspace: WorkspaceId,
        limit: usize,
    ) -> Result<WorkspaceSecrets, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(vars::pg)?;
        let rows = vars::in_scope(&mut conn, workspace, Scope::Workspace, None).await?;
        drop(conn);
        let secrets: Vec<&Variable> = rows
            .iter()
            .filter(|v| matches!(v.kind, VariableKind::Secret | VariableKind::Generated))
            .collect();
        let mut out = WorkspaceSecrets::default();
        // Past the limit none is read: never only some of them.
        if secrets.len() > limit {
            out.over = true;
            return Ok(out);
        }
        let pinned = secrets.iter().copied().map(pinned_of).collect();
        let values = self.values_at(workspace, pinned, Past::Current).await?;
        for (v, value) in secrets.iter().zip(values) {
            match value {
                Some(Ok(value)) => out.values.push((v.name.clone(), value)),
                Some(Err(name)) => out.unread.push(name),
                None => {}
            }
        }
        Ok(out)
    }

    async fn workspace_secrets_page(
        &self,
        workspace: WorkspaceId,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        let size = size.clamp(1, MAX_PAGE);
        let mut conn = self.0.pool.acquire().await.map_err(vars::pg)?;
        let mut rows = vars::workspace_secrets_after(
            &mut conn,
            workspace,
            after,
            i64::try_from(size + 1).unwrap_or(i64::MAX),
        )
        .await?;
        drop(conn);
        let next = (rows.len() > size).then(|| {
            rows.truncate(size);
            rows.last().map(|v| v.id.clone())
        });
        let mut page = SecretsPage {
            next: next.flatten(),
            ..SecretsPage::default()
        };
        let pinned = rows.iter().map(pinned_of).collect();
        let values = self.values_at(workspace, pinned, Past::Current).await?;
        for (v, value) in rows.iter().zip(values) {
            match value {
                Some(Ok(value)) => page.values.push((v.name.clone(), value)),
                Some(Err(name)) => page.unread.push(name),
                None => {}
            }
        }
        Ok(page)
    }

    async fn retired_secrets_page(
        &self,
        workspace: WorkspaceId,
        since: time::OffsetDateTime,
        after: Option<&str>,
        size: usize,
    ) -> Result<SecretsPage, OneError> {
        let size = size.clamp(1, MAX_PAGE);
        let after = after
            .map(|cursor| {
                cursor
                    .parse::<i64>()
                    .map_err(|_| OneError::invalid("not a cursor of retired values"))
            })
            .transpose()?;
        let mut conn = self.0.pool.acquire().await.map_err(vars::pg)?;
        let mut rows = vars::retired_after(
            &mut conn,
            workspace,
            since,
            after,
            i64::try_from(size + 1).unwrap_or(i64::MAX),
        )
        .await?;
        drop(conn);
        let next = (rows.len() > size).then(|| {
            rows.truncate(size);
            rows.last().map(|r| r.seq.to_string())
        });
        let mut page = SecretsPage {
            next: next.flatten(),
            ..SecretsPage::default()
        };
        let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
        let pinned = rows
            .into_iter()
            .map(|r| {
                Some(Pinned {
                    id: r.variable_id,
                    name: r.name,
                    backend: r.backend,
                    version: r.value_version,
                })
            })
            .collect();
        let values = self.values_at(workspace, pinned, Past::Named).await?;
        for (name, value) in names.into_iter().zip(values) {
            match value {
                Some(Ok(value)) => page.values.push((name, value)),
                Some(Err(name)) => page.unread.push(name),
                None => {}
            }
        }
        Ok(page)
    }

    async fn workspace_secrets_generation(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Option<i64>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(vars::pg)?;
        vars::generation(&mut conn, workspace).await.map(Some)
    }
}

/// The most names a page of [`ResolveConfig::workspace_secrets_page`] holds.
const MAX_PAGE: usize = 500;

impl Resolver {
    /// The value the variable `id`, named `name`, keeps in `backend` at `version` (the latest
    /// when `None`), as [`pinned_of`] pins a workspace's own variable; `past` says what a
    /// version past its backend's retention answers.
    ///
    /// # Errors
    /// A backend that cannot be reached now: the caller tries again.
    async fn value_at(
        &self,
        workspace: WorkspaceId,
        id: &str,
        name: &str,
        backend: String,
        version: Option<String>,
        past: Past,
    ) -> Result<Option<Result<SecretValue, String>>, OneError> {
        let target = SecretTarget {
            workspace,
            project: None,
            actor: None,
            slot: Some(id.to_owned()),
        };
        let address = SecretAddress {
            backend,
            address: target.address(SLOT_ENVIRONMENT, name),
            version,
        };
        answer_of(name, self.fetch(workspace, &address).await, past)
    }

    /// [`Self::value_at`] for many values, in their order (`None`: a row with no backend, so no
    /// value). Those a backend keeps at a slot are read together, one
    /// [`ever_one_secrets_api::SecretsBackend::resolve_versions`] per backend, not one round trip
    /// each: read one at a time, a thousand values took 16 to 23 ms each on a loaded machine,
    /// most of a step's 25 s to build its filter. Each answers what [`Self::value_at`] would.
    /// The others (a bound manager's key, a connected account's slot, a backend without slots),
    /// and a group its backend could not read together, are read one at a time, as before.
    ///
    /// # Errors
    /// As [`Self::value_at`]: a backend that cannot be reached now.
    async fn values_at(
        &self,
        workspace: WorkspaceId,
        values: Vec<Option<Pinned>>,
        past: Past,
    ) -> Result<Vec<Option<Result<SecretValue, String>>>, OneError> {
        let mut answers: Vec<Option<Option<Result<SecretValue, String>>>> =
            values.iter().map(|_| None).collect();
        let mut groups: BTreeMap<&str, Vec<(usize, &Pinned)>> = BTreeMap::new();
        for (i, value) in values.iter().enumerate() {
            match value {
                None => answers[i] = Some(None),
                // Not a bound manager's key (as `external::binding_of` reads it), nor a
                // connected account's slot: those keep their own path.
                Some(v) if !v.backend.starts_with("ext:") && refuse_account_slot(&v.id).is_ok() => {
                    groups.entry(v.backend.as_str()).or_default().push((i, v));
                }
                Some(_) => {}
            }
        }
        for (id, at) in &groups {
            let Some(backend) = self.0.backends.get(id).filter(|b| b.addresses_slots()) else {
                continue;
            };
            let reads: Vec<VersionRead> = at
                .iter()
                .map(|(_, v)| VersionRead {
                    target: SecretTarget {
                        workspace,
                        project: None,
                        actor: None,
                        slot: Some(v.id.clone()),
                    },
                    environment: SLOT_ENVIRONMENT.to_owned(),
                    name: v.name.clone(),
                    version: v.version.clone(),
                })
                .collect();
            // Not read together (an error, or another number of answers than reads): these
            // are read one at a time below, which says what failed, value by value.
            if let Ok(found) = backend.resolve_versions(&reads).await
                && found.len() == reads.len()
            {
                for (&(i, v), found) in at.iter().zip(found) {
                    answers[i] = Some(answer_of(&v.name, fetched_of(&v.name, found), past)?);
                }
            }
        }
        let mut out = Vec::with_capacity(values.len());
        for (value, answer) in values.into_iter().zip(answers) {
            out.push(match (answer, value) {
                (Some(answer), _) => answer,
                (None, Some(v)) => {
                    self.value_at(workspace, &v.id, &v.name, v.backend, v.version, past)
                        .await?
                }
                (None, None) => None,
            });
        }
        Ok(out)
    }
}

/// What [`Resolver::value_at`] answers for `name`, from what its backend gave (the value and
/// whether its version was past retention): `None` for no value, `Some(Err(name))` for one that
/// does not read (refused for good, or a retired one past retention when `past` names it).
///
/// # Errors
/// A backend that cannot be reached now: the caller tries again.
fn answer_of(
    name: &str,
    fetched: Result<(SecretValue, bool), OneError>,
    past: Past,
) -> Result<Option<Result<SecretValue, String>>, OneError> {
    match fetched {
        Ok((_, true)) if past == Past::Named => Ok(Some(Err(name.to_owned()))),
        Ok((value, _)) => Ok(Some(Ok(value))),
        Err(OneError::NotFound(_)) => Ok(None),
        Err(e @ (OneError::Upstream { .. } | OneError::TooMany(_))) => Err(e),
        Err(_) => Ok(Some(Err(name.to_owned()))),
    }
}

/// A backend's error as the resolver's.
fn backend_error(e: SecretsError) -> OneError {
    match e {
        SecretsError::Other(e) => e,
        other => OneError::invalid(other.to_string()),
    }
}

/// [`Resolver::fetch`]'s answer from what
/// [`ever_one_secrets_api::SecretsBackend::resolve_versions`] found for `name`.
fn fetched_of(
    name: &str,
    found: Result<VersionFound, SecretsError>,
) -> Result<(SecretValue, bool), OneError> {
    match found.map_err(backend_error)? {
        VersionFound::Value(value) => Ok((value, false)),
        VersionFound::Expired(value) => Ok((value, true)),
        VersionFound::Missing => Err(OneError::not_found(format!(
            "the secret `{name}` has no value"
        ))),
    }
}

/// What a step gets of a workspace's own secret or generated variable `v`: the version its row
/// pins, as the resolver addresses it (`slot_address`), else (a row written before it knew its
/// version) the backend's latest. Never simply the latest: a set that wrote its backend and then
/// lost its row (`changed-meanwhile`) leaves a newer value there that no step gets. `None` when it
/// has no backend, so no value yet (nothing to hide).
fn pinned_of(v: &Variable) -> Option<Pinned> {
    v.backend.clone().map(|backend| Pinned {
        id: v.id.clone(),
        name: v.name.clone(),
        backend,
        version: v.value_version.clone(),
    })
}

/// One value [`Resolver::values_at`] reads, as [`Resolver::value_at`] is given it.
struct Pinned {
    /// The variable's id: its slot.
    id: String,
    name: String,
    backend: String,
    version: Option<String>,
}

/// What [`Resolver::value_at`] answers for a version past its backend's retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Past {
    /// The current value, as a step's resolution gets it (decision 20): a variable's own value.
    Current,
    /// The variable's name, as a value that does not read: a retired
    /// value, whose current value stands in for nothing (the redactor holds that one anyway).
    Named,
}

/// A connected account's credential (spec 081 / H60: `<workspace>/acc_…/_/<field>`) is read by
/// the `accounts` plugin only, through its own backend call: no variable, reference, release or
/// pinned piece resolves it here, whatever address it names.
fn refuse_account_slot(scope: &str) -> Result<(), OneError> {
    if ever_one_secrets_api::account_slot(scope) {
        return Err(OneError::Forbidden(
            "a connected account's credential is not a variable or a secret".into(),
        ));
    }
    Ok(())
}

impl Resolver {
    /// One secret value by address, in the caller's workspace only, and whether its pinned
    /// version was gone so that the current value stands in (decision 20). A connected account's
    /// credential address is refused ([`refuse_account_slot`]).
    async fn fetch(
        &self,
        workspace: WorkspaceId,
        address: &SecretAddress,
    ) -> Result<(SecretValue, bool), OneError> {
        if let Some(binding) = crate::external::binding_of(address) {
            return crate::external::fetch(&self.0, workspace, binding, address).await;
        }
        let mut parts = address.address.splitn(4, '/');
        let (Some(ws), Some(scope), Some(environment), Some(name)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(OneError::invalid("a malformed secret address"));
        };
        if ws != workspace.to_string() {
            return Err(OneError::Forbidden(
                "a secret address of another workspace".into(),
            ));
        }
        refuse_account_slot(scope)?;
        let backend = self.0.backends.get(&address.backend).ok_or_else(|| {
            OneError::NotConfigured(format!(
                "the `{}` secrets backend is not configured here",
                address.backend
            ))
        })?;
        let target = if backend.addresses_slots() {
            SecretTarget {
                workspace,
                project: None,
                actor: None,
                slot: Some(scope.to_owned()),
            }
        } else {
            let project = if scope == TEAM {
                None
            } else {
                Some(self.0.projects.by_id(scope).await?)
            };
            SecretTarget {
                workspace,
                project,
                actor: None,
                slot: None,
            }
        };
        let mut expired = false;
        if let Some(version) = &address.version {
            match backend
                .resolve_version(&target, environment, name, version)
                .await
            {
                Ok(Some(value)) => return Ok((value, false)),
                // Past retention: the current value, and the caller is told (decision 20).
                Ok(None) => expired = true,
                // A backend without versions has only the current value.
                Err(SecretsError::Unsupported(_)) => {}
                Err(e) => return Err(backend_error(e)),
            }
        }
        backend
            .resolve(&target, environment, &[name.to_owned()])
            .await
            .map_err(backend_error)?
            .remove(name)
            .map(|value| (value, expired))
            .ok_or_else(|| OneError::not_found(format!("the secret `{name}` has no value")))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_deploy_api::workload::SecretPiece;
    use ever_one_secrets_api::config::{Phase, Scope, VariableKind, VariablePhase};

    use super::{Layer, choose, layer_of, refuse_account_slot, tidy};
    use crate::vars::{Place, Variable};

    /// Spec 081: an account credential's slot is refused by the generic path;
    /// control: a variable's slot, a project and the team scope are not.
    #[test]
    fn an_account_credential_slot_is_refused() {
        let account = format!("acc_{}", ulid::Ulid::new());
        assert!(matches!(
            refuse_account_slot(&account),
            Err(ever_one_core::OneError::Forbidden(_))
        ));
        for scope in ["var_01JTESTVARIABLE", "prj_01JTESTPROJECT", "_team"] {
            assert!(refuse_account_slot(scope).is_ok(), "{scope}");
        }
    }

    const LAYERS: [Layer; 6] = [
        Layer::Own,
        Layer::Environment,
        Layer::ProjectNarrowed,
        Layer::Project,
        Layer::WorkspaceNarrowed,
        Layer::Workspace,
    ];

    fn variable(layer: Layer, inherit: bool, phase: VariablePhase) -> Variable {
        let (scope, narrowed) = match layer {
            Layer::Own => (Scope::Resource, false),
            Layer::Environment => (Scope::Environment, false),
            Layer::ProjectNarrowed => (Scope::Project, true),
            Layer::Project => (Scope::Project, false),
            Layer::WorkspaceNarrowed => (Scope::Workspace, true),
            Layer::Workspace => (Scope::Workspace, false),
        };
        Variable {
            id: format!("var_{layer:?}"),
            place: Place {
                scope,
                project_id: None,
                environment_id: None,
                environment_name: narrowed.then(|| "production".to_owned()),
                resource_id: None,
            },
            name: "X".into(),
            kind: VariableKind::Plain,
            value_sealed: None,
            backend: None,
            value_version: None,
            external: None,
            generator: None,
            file: None,
            phase,
            inherit,
            multiline: false,
            literal: false,
            required: false,
            description: None,
            position: 0,
            version: 1,
            updated_by: None,
            updated_at: time::OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn shared(layer: Layer) -> bool {
        !matches!(layer, Layer::Own | Layer::Environment)
    }

    /// A-H09-2: over every set of layers holding one name, and every choice of `inherit` on
    /// the shared ones, the resource receives the highest present layer that is injected —
    /// resource and environment always, shared ones only when inherited — or nothing.
    #[test]
    fn precedence_holds_over_every_scope_set() {
        let mut checked = 0;
        for present in 0u32..64 {
            for inherits in 0u32..16 {
                let mut layers: BTreeMap<Layer, BTreeMap<String, Variable>> = BTreeMap::new();
                let mut shared_index = 0;
                let mut expected = None;
                for (i, layer) in LAYERS.iter().enumerate() {
                    let inherit = if shared(*layer) {
                        let on = inherits & (1 << shared_index) != 0;
                        shared_index += 1;
                        on
                    } else {
                        false
                    };
                    if present & (1 << i) == 0 {
                        continue;
                    }
                    let v = variable(*layer, inherit, VariablePhase::Runtime);
                    assert_eq!(layer_of(&v), *layer);
                    layers.entry(*layer).or_default().insert("X".into(), v);
                    if expected.is_none() && (!shared(*layer) || inherit) {
                        expected = Some(*layer);
                    }
                }
                let got = choose(&layers, Phase::Runtime).get("X").map(|(l, _)| *l);
                assert_eq!(
                    got, expected,
                    "present {present:06b}, inherit {inherits:04b}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 64 * 16);
    }

    #[test]
    fn a_phase_that_does_not_reach_is_no_candidate() {
        let mut layers: BTreeMap<Layer, BTreeMap<String, Variable>> = BTreeMap::new();
        layers.entry(Layer::Own).or_default().insert(
            "X".into(),
            variable(Layer::Own, false, VariablePhase::Build),
        );
        layers.entry(Layer::Environment).or_default().insert(
            "X".into(),
            variable(Layer::Environment, false, VariablePhase::Runtime),
        );
        assert_eq!(
            choose(&layers, Phase::Runtime).get("X").map(|(l, _)| *l),
            Some(Layer::Environment)
        );
        assert_eq!(
            choose(&layers, Phase::Build).get("X").map(|(l, _)| *l),
            Some(Layer::Own)
        );
    }

    #[test]
    fn text_pieces_join() {
        let address = ever_one_deploy_api::workload::SecretAddress {
            backend: "ever".into(),
            address: "w/s/_/X".into(),
            version: None,
        };
        assert_eq!(
            tidy(vec![
                SecretPiece::Text("a".into()),
                SecretPiece::Text(String::new()),
                SecretPiece::Text("b".into()),
                SecretPiece::Secret(address.clone()),
                SecretPiece::Text("c".into()),
            ]),
            vec![
                SecretPiece::Text("ab".into()),
                SecretPiece::Secret(address),
                SecretPiece::Text("c".into()),
            ]
        );
    }
}
