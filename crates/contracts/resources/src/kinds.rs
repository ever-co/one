//! Resource kinds (spec 022 / H01 decisions 1–2, 23): what a plugin registers so the core knows
//! only the envelope.
//!
//! A [`KindRegistration`] gives the kind's id, its JSON Schema (checked by the fail-closed
//! [`crate::schema`] validator, compiled once when the kind is registered), a `compile` function
//! from the kind's spec to a [`Workload`], the kind's permission tokens, its console component, and
//! (decision 23) the outputs other resources may reference and the edges the project canvas draws.
//! Every field after the first three has a default, so a kind declares only what it uses:
//!
//! ```
//! # use ever_one_resources_api::kinds::{CompileError, EnvCtx, KindRegistration, Resolver, Spec};
//! # use ever_one_deploy_api::workload::Workload;
//! fn compile(_: &Spec, _: &EnvCtx<'_>, _: &dyn Resolver) -> Result<Workload, CompileError> {
//!     Ok(Workload::empty())
//! }
//! const NOTE: KindRegistration = KindRegistration::new("note", r#"{"type":"object"}"#, compile);
//! assert!(NOTE.outputs.is_empty());
//! ```
//!
//! Plugins register into the shared [`ResourceKinds`] slot at `init`. A *provisional* registration
//! (the `resources` plugin's baseline kinds) gives way to a real one with the same id, whichever
//! registers first; two real registrations of one id are refused.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::{ImageRef, SecretAddress, SecretRef, Workload};
use serde::Serialize;
use serde_json::Value;

use crate::model::EnvironmentKind;
use crate::schema::{Problem, Schema};

/// A kind's desired spec, as stored in the envelope (`p_resources.resources.spec`).
pub type Spec = Value;

/// Why a spec did not compile.
pub type CompileError = Vec<Problem>;

/// Where a spec is compiled: the resource's project, environment and name.
#[derive(Debug, Clone, Copy)]
pub struct EnvCtx<'a> {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project's id.
    pub project_id: &'a str,
    /// The environment's name.
    pub environment: &'a str,
    /// The environment's kind.
    pub environment_kind: EnvironmentKind,
    /// The resource's name.
    pub resource: &'a str,
    /// The namespace the resource's Services answer in when it is placed on a cluster (spec 035 /
    /// H14, from [`crate::ClusterNamespaces`]); `None` elsewhere, or where nobody looked.
    pub cluster_namespace: Option<&'a str>,
}

/// What a spec's references resolve to at release time (decision 14).
pub trait Resolver: Send + Sync {
    /// The digest an image reference (`registry/repo:tag` or `registry/repo@digest`) stands for
    /// now; `None` when it cannot be resolved.
    fn image(&self, reference: &str) -> Option<ImageRef>;

    /// The secret reference standing for another resource's output (`db.url`); `None` when the
    /// resource or output does not exist, or is refused (see [`Self::refusal`]).
    fn output(&self, resource: &str, output: &str) -> Option<SecretRef>;

    /// Why [`Self::output`] answered `None` for an output that exists but this resource may not
    /// take (spec 035 / H14: it answers inside a cluster namespace the consumer is not in); `None`
    /// when it does not exist (the default).
    fn refusal(&self, resource: &str, output: &str) -> Option<String> {
        let _ = (resource, output);
        None
    }
}

/// A resolver that resolves nothing (dry runs, kinds without references).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoReferences;

impl Resolver for NoReferences {
    fn image(&self, reference: &str) -> Option<ImageRef> {
        // A reference that already names a digest needs no lookup.
        let (name, digest) = reference.split_once('@')?;
        let (registry, repository) = name.split_once('/')?;
        ever_one_deploy_api::workload::valid_digest(digest).then(|| ImageRef {
            registry: registry.to_owned(),
            repository: repository.to_owned(),
            digest: digest.to_owned(),
        })
    }

    fn output(&self, _resource: &str, _output: &str) -> Option<SecretRef> {
        None
    }
}

/// A kind's compile function.
pub type CompileFn = fn(&Spec, &EnvCtx<'_>, &dyn Resolver) -> Result<Workload, CompileError>;

/// The compile function of a kind managed elsewhere ([`KindRegistration::managed_elsewhere`]):
/// no workload. The resource model never releases or places such a resource, so this is never
/// deployed; it only lets the kind register through the same [`KindRegistration`].
///
/// # Errors
/// Never.
pub fn no_workload(_: &Spec, _: &EnvCtx<'_>, _: &dyn Resolver) -> Result<Workload, CompileError> {
    Ok(Workload::empty())
}

/// A kind's edges function (the project canvas, spec H25).
pub type EdgesFn = fn(&Spec) -> Vec<EdgeDecl>;

/// A value a resource of this kind offers others (spec H09 decision 8): `internal_url`,
/// `password`. A secret output is only ever passed as a secret reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OutputDecl {
    /// The output's name.
    pub name: &'static str,
    /// Whether its value is a secret.
    pub secret: bool,
}

/// What an output stands for in one resource (spec H09 decision 8): a plain value, or where a
/// secret value lives (never the value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputValue {
    /// A value anyone who may read the resource may see (`internal_url`, `port`).
    Plain(String),
    /// A secret, by address (`password`, `url` of a database).
    Secret(SecretAddress),
}

/// A kind's output-values function: what its declared outputs stand for in one resource. An
/// output a resource cannot give yet (a database not provisioned) is left out.
pub type OutputValuesFn = fn(&Spec, &EnvCtx<'_>) -> BTreeMap<String, OutputValue>;

fn no_output_values(_: &Spec, _: &EnvCtx<'_>) -> BTreeMap<String, OutputValue> {
    BTreeMap::new()
}

/// A link from a resource to another (by name, same environment), for the project canvas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EdgeDecl {
    /// The other resource's name.
    pub to: String,
    /// What the link is (`depends-on`, `mounts`, `reads`).
    pub kind: String,
}

fn no_edges(_: &Spec) -> Vec<EdgeDecl> {
    Vec::new()
}

/// One kind.
#[derive(Debug, Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent registration flags, each set by its own builder method"
)]
pub struct KindRegistration {
    /// The kind's id (`app`, `database`, `zero-site`).
    pub id: &'static str,
    /// The kind's spec as JSON Schema text (the fail-closed subset of [`crate::schema`]).
    pub schema: &'static str,
    /// Spec → workload.
    pub compile: CompileFn,
    /// The permission tokens the kind introduces (the owning plugin declares them).
    pub permissions: &'static [&'static str],
    /// The console component that renders the kind's page (`app.resource`), if any.
    pub console_component: Option<&'static str>,
    /// Whether resources of the kind hold data (an export before destroy; `prevent_destroy` by
    /// default in protected environments, decision 30).
    pub data_bearing: bool,
    /// The outputs other resources may reference (decision 23; empty by default).
    pub outputs: &'static [OutputDecl],
    /// What the outputs stand for in one resource (spec H09; none by default).
    pub output_values: OutputValuesFn,
    /// The outputs whose value names where the resource answers (its host, or a URL carrying it):
    /// inside a cluster namespace they reach only consumers in it (spec 035 / H14; none by
    /// default).
    pub address_outputs: &'static [&'static str],
    /// The edges a spec declares (decision 23; none by default).
    pub edges: EdgesFn,
    /// A baseline registration a real one replaces (see the module documentation).
    pub provisional: bool,
    /// Whether the spec takes the `source` block of spec H08 ([`crate::source`]): the field and
    /// its definitions are merged into the schema when the kind registers.
    pub source: bool,
    /// Whether the spec takes the `deploy` block of spec H10 ([`crate::deploy`]), merged like
    /// `source`.
    pub deploy: bool,
    /// What a resource of the kind stands for runs outside the platform's deploys (spec 080 /
    /// H59: an adopted thing, operated where it runs). The resource model cuts no release of it
    /// and places it nowhere, and only the plugin that registered the kind ([`Self::owner`])
    /// makes, changes and removes such resources, through the `Resources` slot (`create_owned`,
    /// `remove_owned`).
    pub managed_elsewhere: bool,
    /// The plugin (its manifest id) that registered a kind managed elsewhere: the only caller the
    /// resource model makes, lists and removes such resources for. `None` for every other kind.
    pub owner: Option<&'static str>,
    /// Whether the spec takes the `build` block of spec H11 ([`crate::build`]), merged like
    /// `source`.
    pub build: bool,
}

impl KindRegistration {
    /// A kind with every optional field at its default.
    #[must_use]
    pub const fn new(id: &'static str, schema: &'static str, compile: CompileFn) -> Self {
        Self {
            id,
            schema,
            compile,
            permissions: &[],
            console_component: None,
            data_bearing: false,
            outputs: &[],
            output_values: no_output_values,
            address_outputs: &[],
            edges: no_edges,
            provisional: false,
            source: false,
            deploy: false,
            managed_elsewhere: false,
            owner: None,
            build: false,
        }
    }

    /// The kind stands for something that runs outside the platform's deploys (see the field),
    /// and `owner` (the registering plugin's manifest id) alone makes and removes its resources.
    /// Its `compile` is usually [`no_workload`].
    #[must_use]
    pub const fn managed_elsewhere(mut self, owner: &'static str) -> Self {
        self.managed_elsewhere = true;
        self.owner = Some(owner);
        self
    }

    /// With permission tokens.
    #[must_use]
    pub const fn with_permissions(mut self, permissions: &'static [&'static str]) -> Self {
        self.permissions = permissions;
        self
    }

    /// With a console component.
    #[must_use]
    pub const fn with_console_component(mut self, component: &'static str) -> Self {
        self.console_component = Some(component);
        self
    }

    /// Marks the kind data-bearing.
    #[must_use]
    pub const fn data_bearing(mut self) -> Self {
        self.data_bearing = true;
        self
    }

    /// With outputs.
    #[must_use]
    pub const fn with_outputs(mut self, outputs: &'static [OutputDecl]) -> Self {
        self.outputs = outputs;
        self
    }

    /// With the outputs that name where the resource answers (spec 035 / H14).
    #[must_use]
    pub const fn with_address_outputs(mut self, outputs: &'static [&'static str]) -> Self {
        self.address_outputs = outputs;
        self
    }

    /// With an output-values function (spec H09).
    #[must_use]
    pub const fn with_output_values(mut self, values: OutputValuesFn) -> Self {
        self.output_values = values;
        self
    }

    /// With an edges function.
    #[must_use]
    pub const fn with_edges(mut self, edges: EdgesFn) -> Self {
        self.edges = edges;
        self
    }

    /// Marks the registration provisional.
    #[must_use]
    pub const fn provisional(mut self) -> Self {
        self.provisional = true;
        self
    }

    /// The spec takes a `source` block (spec H08 decision 2).
    #[must_use]
    pub const fn with_source(mut self) -> Self {
        self.source = true;
        self
    }

    /// The spec takes a `deploy` block (spec H10 decisions 5, 9, 12, 15).
    #[must_use]
    pub const fn with_deploy(mut self) -> Self {
        self.deploy = true;
        self
    }

    /// The spec takes a `build` block (spec H11 decisions 7 and 23).
    #[must_use]
    pub const fn with_build(mut self) -> Self {
        self.build = true;
        self
    }
}

/// What a listing shows about a kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KindInfo {
    /// The id.
    pub id: &'static str,
    /// Whether it holds data.
    pub data_bearing: bool,
    /// Its outputs.
    pub outputs: Vec<OutputDecl>,
    /// Its console component.
    pub console_component: Option<&'static str>,
    /// Whether only the baseline registration is installed.
    pub provisional: bool,
    /// Whether it stands for something that runs outside the platform's deploys (no release, no
    /// placement; its owner makes and removes it).
    pub managed_elsewhere: bool,
}

struct Registered {
    kind: KindRegistration,
    schema: Arc<Schema>,
}

/// Why a kind was not registered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    /// Its id is not `[a-z][a-z0-9-]{0,30}`.
    #[error("`{0}` is not a kind id")]
    BadId(String),
    /// Its schema does not compile (fail closed).
    #[error("kind `{id}`: {why}")]
    BadSchema {
        /// The kind.
        id: String,
        /// The compiler's message.
        why: String,
    },
    /// Two plugins registered the same kind.
    #[error("kind `{0}` is registered twice")]
    Duplicate(String),
}

/// The shared registry of kinds (filled by plugins at `init`).
#[derive(Clone, Default)]
pub struct ResourceKinds {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<Registered>>>>,
}

impl std::fmt::Debug for ResourceKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceKinds")
            .field("kinds", &self.ids())
            .finish()
    }
}

fn valid_kind_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    matches!(bytes.first(), Some(b) if b.is_ascii_lowercase())
        && bytes.len() <= 31
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

impl ResourceKinds {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a kind, compiling its schema.
    ///
    /// # Errors
    /// A bad id, a schema that does not compile, or a second real registration of one id.
    pub fn register(&self, kind: KindRegistration) -> Result<(), RegisterError> {
        if !valid_kind_id(kind.id) {
            return Err(RegisterError::BadId(kind.id.to_owned()));
        }
        let mut root: Value =
            serde_json::from_str(kind.schema).map_err(|e| RegisterError::BadSchema {
                id: kind.id.to_owned(),
                why: e.to_string(),
            })?;
        if kind.source {
            crate::source::compose(&mut root).map_err(|why| RegisterError::BadSchema {
                id: kind.id.to_owned(),
                why,
            })?;
        }
        if kind.deploy {
            crate::deploy::compose(&mut root).map_err(|why| RegisterError::BadSchema {
                id: kind.id.to_owned(),
                why,
            })?;
        }
        if kind.build {
            crate::build::compose(&mut root).map_err(|why| RegisterError::BadSchema {
                id: kind.id.to_owned(),
                why,
            })?;
        }
        let schema = Schema::compile(root).map_err(|why| RegisterError::BadSchema {
            id: kind.id.to_owned(),
            why,
        })?;
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = map.get(kind.id) {
            match (existing.kind.provisional, kind.provisional) {
                // The real one stays, whichever came first.
                (false, true) => return Ok(()),
                (true, false) => {}
                (true, true) | (false, false) => {
                    return Err(RegisterError::Duplicate(kind.id.to_owned()));
                }
            }
        }
        map.insert(
            kind.id,
            Arc::new(Registered {
                kind,
                schema: Arc::new(schema),
            }),
        );
        Ok(())
    }

    fn entry(&self, id: &str) -> Option<Arc<Registered>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    /// One kind.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<KindRegistration> {
        self.entry(id).map(|r| r.kind)
    }

    /// Every registered kind's id, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Every kind, as a listing shows it.
    #[must_use]
    pub fn describe(&self) -> Vec<KindInfo> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|r| KindInfo {
                id: r.kind.id,
                data_bearing: r.kind.data_bearing,
                outputs: r.kind.outputs.to_vec(),
                console_component: r.kind.console_component,
                provisional: r.kind.provisional,
                managed_elsewhere: r.kind.managed_elsewhere,
            })
            .collect()
    }

    /// Whether kind `id` is installed and managed elsewhere (see
    /// [`KindRegistration::managed_elsewhere`]).
    #[must_use]
    pub fn is_managed_elsewhere(&self, id: &str) -> bool {
        self.entry(id).is_some_and(|r| r.kind.managed_elsewhere)
    }

    /// The plugin that owns kind `id`'s resources, when the kind is installed and managed
    /// elsewhere (see [`KindRegistration::owner`]); `None` otherwise.
    #[must_use]
    pub fn owner_of(&self, id: &str) -> Option<&'static str> {
        self.entry(id)
            .filter(|r| r.kind.managed_elsewhere)
            .and_then(|r| r.kind.owner)
    }

    /// The problems `spec` has against kind `id`'s schema; `None` when no such kind is installed.
    #[must_use]
    pub fn validate(&self, id: &str, spec: &Spec) -> Option<Vec<Problem>> {
        self.entry(id).map(|r| r.schema.validate(spec))
    }

    /// Validates and compiles `spec`; `None` when no such kind is installed.
    #[must_use]
    pub fn compile(
        &self,
        id: &str,
        spec: &Spec,
        cx: &EnvCtx<'_>,
        resolver: &dyn Resolver,
    ) -> Option<Result<Workload, CompileError>> {
        let entry = self.entry(id)?;
        let problems = entry.schema.validate(spec);
        if !problems.is_empty() {
            return Some(Err(problems));
        }
        Some((entry.kind.compile)(spec, cx, resolver))
    }

    /// What kind `id`'s declared outputs stand for in one resource (spec H09 decision 8): only
    /// declared outputs are returned, and a secret output only ever as a secret address (an
    /// undeclared or mistyped value from the kind is dropped). Empty for an unknown kind.
    #[must_use]
    pub fn output_values(
        &self,
        id: &str,
        spec: &Spec,
        cx: &EnvCtx<'_>,
    ) -> BTreeMap<String, OutputValue> {
        let Some(entry) = self.entry(id) else {
            return BTreeMap::new();
        };
        (entry.kind.output_values)(spec, cx)
            .into_iter()
            .filter(|(name, value)| {
                entry.kind.outputs.iter().any(|d| {
                    d.name == name && (!d.secret || matches!(value, OutputValue::Secret(_)))
                })
            })
            .collect()
    }

    /// Whether output `output` of kind `id` names where its resource answers (spec 035 / H14);
    /// `false` for an unknown kind.
    #[must_use]
    pub fn is_address_output(&self, id: &str, output: &str) -> bool {
        self.entry(id)
            .is_some_and(|e| e.kind.address_outputs.contains(&output))
    }

    /// The edges `spec` declares (none for an unknown kind).
    #[must_use]
    pub fn edges(&self, id: &str, spec: &Spec) -> Vec<EdgeDecl> {
        self.entry(id)
            .map(|r| (r.kind.edges)(spec))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::Workload;
    use serde_json::json;

    use super::{
        CompileError, EdgeDecl, EnvCtx, KindRegistration, NoReferences, OutputDecl, RegisterError,
        Resolver, ResourceKinds, Spec,
    };
    use crate::model::EnvironmentKind;
    use crate::schema::Problem;

    fn compile(
        spec: &Spec,
        cx: &EnvCtx<'_>,
        refs: &dyn Resolver,
    ) -> Result<Workload, CompileError> {
        let image = spec["image"].as_str().unwrap_or_default();
        let image = refs.image(image).ok_or_else(|| {
            vec![Problem::new(
                "/image",
                format!("`{image}` does not resolve"),
            )]
        })?;
        Ok(serde_json::from_value(json!({
            "processes": [{ "name": cx.resource, "image": image }]
        }))
        .unwrap())
    }

    const SCHEMA: &str = r#"{ "type": "object", "required": ["image"], "additionalProperties": false,
                             "properties": { "image": { "type": "string" } } }"#;

    /// A-H01-14: a kind that declares neither outputs nor edges compiles (this constant is the
    /// proof) and gets the empty defaults.
    const PLAIN: KindRegistration = KindRegistration::new("fake", SCHEMA, compile);

    fn edges(spec: &Spec) -> Vec<EdgeDecl> {
        spec["image"]
            .as_str()
            .map(|_| {
                vec![EdgeDecl {
                    to: "db".into(),
                    kind: "depends-on".into(),
                }]
            })
            .unwrap_or_default()
    }

    const RICH: KindRegistration = KindRegistration::new("rich", SCHEMA, compile)
        .with_outputs(&[OutputDecl {
            name: "internal_url",
            secret: false,
        }])
        .with_edges(edges)
        .data_bearing();

    fn cx() -> EnvCtx<'static> {
        EnvCtx {
            workspace: WorkspaceId::new(),
            project_id: "p1",
            environment: "production",
            environment_kind: EnvironmentKind::Production,
            resource: "web",
            cluster_namespace: None,
        }
    }

    #[test]
    fn a_kind_without_the_new_fields_gets_empty_defaults() {
        assert!(PLAIN.outputs.is_empty());
        assert!((PLAIN.edges)(&json!({ "image": "x" })).is_empty());
        const { assert!(!PLAIN.data_bearing && !PLAIN.provisional) };
        assert_eq!(RICH.outputs.len(), 1);
        assert_eq!((RICH.edges)(&json!({ "image": "x" })).len(), 1);
    }

    #[test]
    fn the_fake_kind_validates_and_compiles() {
        let kinds = ResourceKinds::new();
        kinds.register(PLAIN).unwrap();
        let digest = "sha256:0000000000000000000000000000000000000000000000000000000000000002";
        let spec = json!({ "image": format!("ghcr.io/acme/shop@{digest}") });
        let workload = kinds
            .compile("fake", &spec, &cx(), &NoReferences)
            .unwrap()
            .unwrap();
        assert_eq!(workload.processes[0].image.digest, digest);
        // A tag does not resolve without a registry: the kind says so.
        let tagged = kinds
            .compile(
                "fake",
                &json!({ "image": "ghcr.io/acme/shop:1.4" }),
                &cx(),
                &NoReferences,
            )
            .unwrap();
        assert!(tagged.is_err());
        let bad = kinds
            .validate("fake", &json!({ "image": 1, "x": true }))
            .unwrap();
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(kinds.validate("ghost", &spec).is_none());
    }

    /// Spec 080: a kind that stands for something run elsewhere registers like any other, compiles
    /// to no workload, and says so (control: a plain kind does not).
    #[test]
    fn a_kind_managed_elsewhere_compiles_to_no_workload_and_says_so() {
        const ADOPTED: KindRegistration = KindRegistration::new(
            "adopted",
            r#"{ "type": "object", "required": ["item_key"],
                 "properties": { "item_key": { "type": "string" } } }"#,
            super::no_workload,
        )
        .managed_elsewhere("discovery");
        let kinds = ResourceKinds::new();
        kinds.register(ADOPTED).unwrap();
        kinds.register(PLAIN).unwrap();
        // The registration names the plugin that owns its resources (control: a plain kind has no
        // owner, an unknown kind neither).
        assert_eq!(kinds.owner_of("adopted"), Some("discovery"));
        assert_eq!(kinds.owner_of("fake"), None);
        assert_eq!(kinds.owner_of("ghost"), None);
        const { assert!(PLAIN.owner.is_none()) };
        let workload = kinds
            .compile(
                "adopted",
                &json!({ "item_key": "unit:x" }),
                &cx(),
                &NoReferences,
            )
            .unwrap()
            .unwrap();
        assert_eq!(workload, Workload::empty());
        assert!(kinds.is_managed_elsewhere("adopted"));
        assert!(!kinds.is_managed_elsewhere("fake"), "control");
        assert!(!kinds.is_managed_elsewhere("ghost"));
        let described = kinds.describe();
        assert!(
            described
                .iter()
                .all(|k| k.managed_elsewhere == (k.id == "adopted"))
        );
        const { assert!(!PLAIN.managed_elsewhere) };
    }

    #[test]
    fn registration_is_fail_closed_and_unique() {
        let kinds = ResourceKinds::new();
        let unknown_keyword = KindRegistration::new("odd", r#"{ "oneOf": [] }"#, compile);
        assert!(matches!(
            kinds.register(unknown_keyword),
            Err(RegisterError::BadSchema { .. })
        ));
        assert!(matches!(
            kinds.register(KindRegistration::new("Bad", SCHEMA, compile)),
            Err(RegisterError::BadId(_))
        ));
        kinds.register(PLAIN).unwrap();
        assert!(matches!(
            kinds.register(PLAIN),
            Err(RegisterError::Duplicate(_))
        ));
        // A provisional kind gives way to a real one in either order.
        let baseline =
            KindRegistration::new("rich", r#"{ "type": "object" }"#, compile).provisional();
        kinds.register(baseline).unwrap();
        kinds.register(RICH).unwrap();
        assert!(!kinds.get("rich").unwrap().provisional);
        kinds.register(baseline).unwrap();
        assert!(
            !kinds.get("rich").unwrap().provisional,
            "the real one stays"
        );
        assert_eq!(kinds.ids(), vec!["fake", "rich"]);
        assert_eq!(kinds.edges("rich", &json!({ "image": "x" })).len(), 1);
    }
}
