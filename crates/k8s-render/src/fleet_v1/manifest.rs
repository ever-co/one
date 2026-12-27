//! The app manifest (`ever-app.json`, schema version 1) as typed values.
//!
//! The JSON Schema (`schema/ever-app.schema.json`) is the contract; these types mirror it, and
//! The `apps` plugin (`validate`) runs the schema before it parses into them, so a document that reaches
//! these types has the shapes the schema promises.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One of the three environments (`dev`, `stage`, `prod`: one per branch of the cascade).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Env {
    /// `develop` → `:dev`.
    Dev,
    /// `stage` → `:stage`.
    Stage,
    /// `main` → `:prod`.
    Prod,
}

impl Env {
    /// Every environment, in promotion order.
    pub const ALL: [Self; 3] = [Self::Dev, Self::Stage, Self::Prod];

    /// `dev`, `stage` or `prod`: the namespace suffix and the image tag.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Stage => "stage",
            Self::Prod => "prod",
        }
    }

    /// The Git branch that builds this environment's tag.
    #[must_use]
    pub const fn branch(self) -> &'static str {
        match self {
            Self::Dev => "develop",
            Self::Stage => "stage",
            Self::Prod => "main",
        }
    }

    /// Parses `dev`, `stage` or `prod`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == text)
    }
}

impl std::fmt::Display for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A value for each environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerEnv<T> {
    /// dev.
    pub dev: T,
    /// stage.
    pub stage: T,
    /// prod.
    pub prod: T,
}

impl<T> PerEnv<T> {
    /// The value for `env`.
    #[must_use]
    pub const fn get(&self, env: Env) -> &T {
        match env {
            Env::Dev => &self.dev,
            Env::Stage => &self.stage,
            Env::Prod => &self.prod,
        }
    }
}

/// A value for some environments (an environment left out has none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SomeEnvs<T> {
    /// dev.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<T>,
    /// stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<T>,
    /// prod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prod: Option<T>,
}

impl<T> SomeEnvs<T> {
    /// The value for `env`, if it has one.
    #[must_use]
    pub const fn get(&self, env: Env) -> Option<&T> {
        match env {
            Env::Dev => self.dev.as_ref(),
            Env::Stage => self.stage.as_ref(),
            Env::Prod => self.prod.as_ref(),
        }
    }
}

/// The whole manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppManifest {
    /// Where an editor finds the schema (ignored).
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Always 1.
    pub schema_version: u32,
    /// The stable id: namespace `<id>-<env>`.
    pub id: String,
    /// The product name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// `owner/name` on GitHub.
    pub repo: String,
    /// SPDX expression.
    pub license: String,
    /// `global` (`per_tenant` is reserved).
    pub modes: Vec<Mode>,
    /// Image role → repository (no tag).
    pub images: BTreeMap<String, String>,
    /// What runs.
    pub processes: Vec<Process>,
    /// The health endpoints.
    pub health: Health,
    /// Who reaches which process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
    /// Non-secret configuration.
    #[serde(default, skip_serializing_if = "EnvConfig::is_empty")]
    pub env: EnvConfig,
    /// Where the secrets live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Secrets>,
    /// The Postgres database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<Database>,
    /// The Rauthy client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// The catalogue card.
    pub catalog: Catalog,
}

impl AppManifest {
    /// The process named `name`.
    #[must_use]
    pub fn process(&self, name: &str) -> Option<&Process> {
        self.processes.iter().find(|p| p.name == name)
    }

    /// The route named `name`.
    #[must_use]
    pub fn route(&self, name: &str) -> Option<&Route> {
        self.routes.iter().find(|r| r.name == name)
    }

    /// The Kubernetes namespace of `env`.
    #[must_use]
    pub fn namespace(&self, env: Env) -> String {
        format!("{}-{env}", self.id)
    }

    /// The routes served in `env` (not planned, with a host there).
    pub fn served_routes(&self, env: Env) -> impl Iterator<Item = (&Route, &str)> {
        self.routes
            .iter()
            .filter(|r| !r.planned)
            .filter_map(move |r| r.host.get(env).map(|h| (r, h.as_str())))
    }
}

/// How the app is deployed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// One deployment per environment serving every tenant.
    Global,
    /// One deployment per tenant (reserved).
    PerTenant,
}

/// One process: a Deployment, and a Service when it has ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    /// Its name.
    pub name: String,
    /// An image role.
    pub image: String,
    /// Overrides the image's entrypoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Arguments after the entrypoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Listening ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    /// Replicas per environment.
    pub replicas: PerEnv<u32>,
    /// Requests and limits.
    pub resources: Resources,
    /// Values pinned on the container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Probe port and path overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probes: Option<Probes>,
    /// Drain time (default 120 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_grace_seconds: Option<u32>,
}

impl Process {
    /// The port named `name`.
    #[must_use]
    pub fn port(&self, name: &str) -> Option<&Port> {
        self.ports.iter().find(|p| p.name == name)
    }

    /// The port the probes use: the named one, else the first; none without ports.
    #[must_use]
    pub fn probe_port(&self) -> Option<&Port> {
        match self.probes.as_ref().and_then(|p| p.port.as_deref()) {
            Some(name) => self.port(name),
            None => self.ports.first(),
        }
    }
}

/// A named port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    /// The port's name (≤ 15 characters, a Kubernetes rule).
    pub name: String,
    /// The number.
    pub port: u16,
}

/// Requests and limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    /// What the scheduler reserves.
    pub requests: Compute,
    /// The ceiling.
    pub limits: Compute,
}

/// CPU and memory quantities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compute {
    /// `100m`, `1`.
    pub cpu: String,
    /// `256Mi`.
    pub memory: String,
}

/// A process's probe settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probes {
    /// The port name (default: the first port).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    /// Overrides `health.liveness`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<String>,
    /// Overrides `health.readiness`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<String>,
    /// Overrides `health.startup`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<String>,
}

/// The app's health endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    /// Liveness path.
    pub liveness: String,
    /// Readiness path.
    pub readiness: String,
    /// Startup path (default: liveness).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<String>,
}

/// One route: an Ingress per environment with a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// Its name.
    pub name: String,
    /// Host per environment.
    pub host: SomeEnvs<String>,
    /// The process it reaches.
    pub process: String,
    /// The process's port name.
    pub port: String,
    /// The path prefix.
    pub path: String,
    /// A streaming (SSE) path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sse: bool,
    /// Paths that bypass an access gate in front of the app, when the operator puts one there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_paths: Vec<String>,
    /// The body limit (default `10m`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_limit: Option<String>,
    /// Declared, not served yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub planned: bool,
}

/// Non-secret configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvConfig {
    /// For every environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub all: BTreeMap<String, String>,
    /// dev (wins over `all`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dev: BTreeMap<String, String>,
    /// stage (wins over `all`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stage: BTreeMap<String, String>,
    /// prod (wins over `all`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prod: BTreeMap<String, String>,
}

impl EnvConfig {
    /// Nothing configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.all.is_empty() && self.dev.is_empty() && self.stage.is_empty() && self.prod.is_empty()
    }

    /// The values only `env` sets.
    #[must_use]
    pub const fn only(&self, env: Env) -> &BTreeMap<String, String> {
        match env {
            Env::Dev => &self.dev,
            Env::Stage => &self.stage,
            Env::Prod => &self.prod,
        }
    }

    /// The `ConfigMap` of `env`: `all`, then the environment's own values on top.
    #[must_use]
    pub fn resolved(&self, env: Env) -> BTreeMap<String, String> {
        let mut out = self.all.clone();
        out.extend(self.only(env).clone());
        out
    }
}

/// Where the secrets live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Secrets {
    /// Always `openbao`.
    pub store: String,
    /// The KV path per environment.
    pub path: PerEnv<String>,
    /// The keys the app expects.
    pub keys: Vec<String>,
    /// Refresh interval (default `1h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<String>,
}

/// The database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// Always `postgres`.
    pub engine: String,
    /// Shared cluster or the app's own.
    pub mode: DatabaseMode,
    /// The CNPG cluster (shared: default `pg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    /// Database name per environment.
    pub name: PerEnv<String>,
    /// Owning role per environment (default: the database name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PerEnv<String>>,
    /// How the processes connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pooler: Option<Pooler>,
    /// The secret key with the URL (default `DATABASE_URL`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_key: Option<String>,
}

impl Database {
    /// The CNPG cluster's name.
    #[must_use]
    pub fn cluster(&self) -> &str {
        self.cluster.as_deref().unwrap_or("pg")
    }

    /// The owning role of `env`'s database.
    #[must_use]
    pub fn owner(&self, env: Env) -> &str {
        self.owner
            .as_ref()
            .map_or_else(|| self.name.get(env), |o| o.get(env))
    }

    /// The pooler (shared cluster: session by default; own cluster: always direct).
    #[must_use]
    pub fn pooler(&self) -> Pooler {
        match (self.mode, self.pooler) {
            (_, Some(p)) => p,
            (DatabaseMode::SharedCluster, None) => Pooler::Session,
            (DatabaseMode::OwnCluster, None) => Pooler::Direct,
        }
    }

    /// The secret key holding the URL.
    #[must_use]
    pub fn url_key(&self) -> &str {
        self.url_key.as_deref().unwrap_or("DATABASE_URL")
    }
}

/// Shared cluster or the app's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DatabaseMode {
    /// A database and role on the fleet's cluster.
    SharedCluster,
    /// The app's own CNPG cluster.
    OwnCluster,
}

/// How the processes reach Postgres.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pooler {
    /// `pg-pooler-session` (advisory locks work).
    Session,
    /// `pg-pooler-apps` (transaction mode).
    Transaction,
    /// The cluster's `-rw` service.
    Direct,
}

/// The Rauthy client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Always `rauthy`.
    pub provider: String,
    /// The OIDC issuer.
    pub issuer: String,
    /// Client id per environment.
    pub client_id: PerEnv<String>,
    /// The secret key holding the client secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<String>,
    /// Redirect URIs to register.
    pub redirects: Vec<Redirect>,
}

/// A redirect URI: a route's host plus a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Redirect {
    /// The route whose host it uses.
    pub route: String,
    /// The path.
    pub path: String,
}

/// The catalogue card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    /// Title.
    pub title: String,
    /// One line.
    pub tagline: String,
    /// A lucide icon name.
    pub icon: String,
    /// A category slug.
    pub category: String,
    /// `soon` (default), `beta` or `live`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<CatalogStatus>,
}

/// What a card says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogStatus {
    /// Announced.
    Soon,
    /// Usable, not final.
    Beta,
    /// Generally available.
    Live,
}
