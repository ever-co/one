//! `apps` — Ever One Apps (spec 021): external products Ever One hosts, each described by an app
//! manifest (`ever-app.json`).
//!
//! - [`schema`]: the manifest's JSON Schema (committed beside the spec as the contract) and the
//!   validator for the part of draft 2020-12 it uses.
//! - [`validate`]: JSON → schema → typed [`manifest::AppManifest`] → the cross-checks.
//! - [`render`]: an app and an environment → the files of the `fleet-v1` repository layout (pure;
//!   the Acme Shop render is a committed fixture). `ever-one apps validate | render | schema`
//!   drives it.
//! - The plugin: manifests from a configured directory (`{"apps":{"dir":"…"}}`, read at boot, a
//!   bad one or two that claim one host, repository or database fail the boot) and from
//!   `p_apps.apps`, registered by staff with `admin:apps` (audited, with an `If-Match` on every
//!   replace). A registered row is checked once per version (`updated_at`) and the result kept.
//!   `GET /v1/apps` and `GET /v1/apps/{id}` are the public catalogue; the full manifest and its
//!   render are staff reads (`admin:read`), since secret paths and key names are an attacker's map.
//!
//! - [`v2`]: schema version 2 (spec 022 / H01 decision 18), a strict superset of version 1, and
//!   its mapping to resources: the plugin registers the `ever-app` format in the resource model's
//!   `ManifestFormats` slot, so `ever-one resources import|export` read and write it (decision 19).
//!   Version 1 checks and renders exactly as before.
//!
//! The plugin applies nothing to a cluster: deploying stays a reviewed `GitOps` commit (spec 021 §2).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod compose;
pub mod schema;
pub mod v2;
pub mod validate;

// The manifest types and the render live in `ever-one-k8s-render` (spec 028 / H07 decision 3:
// one writer of Kubernetes objects). They keep their paths here, so `apps::render::render` and
// `apps::manifest::AppManifest` are what they always were.
pub use ever_one_k8s_render::fleet_v1::{json, manifest, pins, readme, render};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use async_trait::async_trait;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, SignedIn};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_staff_api::Staff;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::Row;

use crate::manifest::{AppManifest, Catalog, CatalogStatus, Env, Mode};
use crate::pins::Pins;
use crate::schema::Problem;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("apps"),
    name: "Apps",
    version: "0.1.0",
    description: "Ever One Apps: app manifests, the catalogue, and the render into GitOps.",
    capabilities: &[Capability::DbOwnSchema, Capability::PluginRoute],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The staff scope that registers and replaces apps.
pub const SCOPE_MANAGE: &str = "admin:apps";
/// The staff scope that reads full manifests and renders.
pub const SCOPE_READ: &str = "admin:read";

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_106_100_000,
    name: "apps",
    sql: include_str!("../migrations/20261106100000_apps.sql"),
}];

/// The largest manifest the API accepts.
const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// A registered row's version: `updated_at` in microseconds since the epoch. It is the app's
/// `ETag`, and the key its checked manifest is kept under.
macro_rules! version_sql {
    () => {
        "(extract(epoch FROM updated_at) * 1000000)::int8"
    };
}

/// The plugin's configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// A directory of manifests (`*.app.json`, `ever-app.json` and `app.json`), read at boot.
    #[serde(default)]
    dir: Option<PathBuf>,
    /// The deployment repository's Git URL, as Argo CD knows it: where a `fleet-v1` render's
    /// applications point. Unset, the render is refused.
    #[serde(default)]
    gitops_repo: Option<String>,
    /// The Image Updater's write-back credentials in dev and stage (`<namespace>/<secret>`).
    /// Unset, it writes back with the credentials Argo CD holds for the repository.
    #[serde(default)]
    gitops_write_back_secret: Option<String>,
}

/// A file the directory loader reads: `*.app.json`, `ever-app.json`, or `app.json` (the name an
/// app repository keeps it under, as Acme Shop's `deploy/ever-one/app.json`).
fn is_manifest_file(name: &str) -> bool {
    name.ends_with(".app.json") || name == "ever-app.json" || name == "app.json"
}

impl Settings {
    fn parse(config: &Value) -> PluginResult<Self> {
        if config.is_null() {
            return Ok(Self::default());
        }
        let settings: Self = serde_json::from_value(config.clone())
            .map_err(|e| PluginError::config(MANIFEST.id, format!("apps: {e}")))?;
        if settings
            .gitops_repo
            .as_deref()
            .is_some_and(|url| url.trim().is_empty())
        {
            return Err(PluginError::config(
                MANIFEST.id,
                "apps: gitops_repo is empty; give the deployment repository's Git URL or leave it out",
            ));
        }
        Ok(settings)
    }

    /// The deployment repository a `fleet-v1` render names, when one is configured.
    fn repo(&self) -> Option<render::Repo> {
        self.gitops_repo.as_ref().map(|url| render::Repo {
            url: url.trim().to_owned(),
            write_back_secret: self.gitops_write_back_secret.clone(),
        })
    }
}

/// Why a `fleet-v1` render is refused on an installation that names no deployment repository.
const NO_REPO: &str = "the apps plugin has no `gitops_repo` setting: set it to the Git URL of the \
     deployment repository Argo CD reads (for example https://git.example.com/acme/deploy.git)";

/// Where a manifest came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The configured directory (read-only through the API).
    Directory,
    /// `p_apps.apps`, registered through the API.
    Registered,
}

/// A loaded app.
#[derive(Debug, Clone)]
struct Loaded {
    manifest: AppManifest,
    raw: Value,
    source: Source,
    /// A registered row's version (its `ETag`); `None` for the directory's.
    version: Option<i64>,
}

/// Every manifest in `dir`, by id.
///
/// # Errors
/// The directory cannot be read, a manifest is invalid (each problem, with its file), two
/// manifests share an id, or two claim one host, repository or database
/// ([`validate::conflicts`]).
pub fn load_dir(dir: &Path) -> Result<BTreeMap<String, (AppManifest, Value)>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_manifest_file)
        })
        .collect();
    paths.sort();
    let mut out = BTreeMap::new();
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut errors = Vec::new();
    for path in paths {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        match validate::parse_manifest(&text) {
            Ok(manifest) => {
                let raw: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if out.contains_key(&manifest.id) {
                    errors.push(format!(
                        "{}: a second manifest with id `{}`",
                        path.display(),
                        manifest.id
                    ));
                } else {
                    files.insert(manifest.id.clone(), path.clone());
                    out.insert(manifest.id.clone(), (manifest, raw));
                }
            }
            Err(problems) => {
                errors.extend(problems.iter().map(|p| format!("{}: {p}", path.display())));
            }
        }
    }
    let manifests: Vec<&AppManifest> = out.values().map(|(m, _)| m).collect();
    for (id, (manifest, _)) in &out {
        let path = files
            .get(id)
            .map_or_else(|| id.clone(), |p| p.display().to_string());
        errors.extend(
            validate::conflicts(manifest, &manifests)
                .iter()
                .map(|p| format!("{path}: {p}")),
        );
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors.join("\n"))
    }
}

/// A registered row as last checked: the version checked, and the app when it passed.
struct Checked {
    version: i64,
    loaded: Option<Arc<Loaded>>,
}

#[derive(Clone)]
struct Deps {
    pool: Option<PgPool>,
    staff: Staff,
    directory: Arc<BTreeMap<String, Arc<Loaded>>>,
    /// The deployment repository a `fleet-v1` render names (`None`: renders are refused).
    repo: Option<Arc<render::Repo>>,
    /// Registered rows by id, each checked once per version: the public catalogue reads it rather
    /// than validating every row on every anonymous request.
    checked: Arc<Mutex<HashMap<String, Checked>>>,
}

impl Deps {
    fn pool(&self) -> ApiResult<&PgPool> {
        self.pool
            .as_ref()
            .ok_or_else(|| ApiError::not_configured("the apps plugin has no database"))
    }

    fn repo(&self) -> ApiResult<&render::Repo> {
        self.repo
            .as_deref()
            .ok_or_else(|| ApiError::not_configured(NO_REPO))
    }

    fn checked(&self) -> MutexGuard<'_, HashMap<String, Checked>> {
        // A panic while holding the lock leaves a map of whole entries; keep using it.
        self.checked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn directory_manifests(&self) -> Vec<&AppManifest> {
        self.directory.values().map(|l| &l.manifest).collect()
    }

    /// Checks a registered row at `version` (unless that version was already checked) and keeps
    /// the result. A row that does not pass (the schema moved on, or a directory app now claims
    /// its host, repository or database) is logged once and not served.
    fn check_row(&self, id: &str, raw: Value, version: i64) -> Option<Arc<Loaded>> {
        if let Some(known) = self.checked().get(id)
            && known.version == version
        {
            return known.loaded.clone();
        }
        let checked = validate::check_manifest(&raw).and_then(|manifest| {
            if manifest.id != id {
                return Err(vec![Problem::new(
                    "/id",
                    format!("the row is `{id}`, the manifest `{}`", manifest.id),
                )]);
            }
            let problems = validate::conflicts(&manifest, &self.directory_manifests());
            if problems.is_empty() {
                Ok(manifest)
            } else {
                Err(problems)
            }
        });
        let loaded = match checked {
            Ok(manifest) => Some(Arc::new(Loaded {
                manifest,
                raw,
                source: Source::Registered,
                version: Some(version),
            })),
            Err(problems) => {
                tracing::warn!(
                    app = %id,
                    problems = %problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "),
                    "apps: a registered manifest does not pass the checks; not served"
                );
                None
            }
        };
        self.checked().insert(
            id.to_owned(),
            Checked {
                version,
                loaded: loaded.clone(),
            },
        );
        loaded
    }

    /// Every app: the directory's, then the registered ones it does not shadow.
    async fn all(&self) -> ApiResult<Vec<Arc<Loaded>>> {
        let mut out: BTreeMap<String, Arc<Loaded>> = self
            .directory
            .iter()
            .map(|(id, loaded)| (id.clone(), Arc::clone(loaded)))
            .collect();
        for loaded in self.registered(None).await? {
            out.entry(loaded.manifest.id.clone()).or_insert(loaded);
        }
        Ok(out.into_values().collect())
    }

    async fn one(&self, id: &str) -> ApiResult<Arc<Loaded>> {
        if let Some(loaded) = self.directory.get(id) {
            return Ok(Arc::clone(loaded));
        }
        self.registered(Some(id))
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::not_found("no such app"))
    }

    /// Registered apps (one, or all), in id order. Only the versions are read on each call; a
    /// row's manifest is fetched and checked when its version is new to this process.
    async fn registered(&self, id: Option<&str>) -> ApiResult<Vec<Arc<Loaded>>> {
        let Some(pool) = self.pool.as_ref() else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(concat!(
            "SELECT id, ",
            version_sql!(),
            " AS version FROM p_apps.apps WHERE ($1::text IS NULL OR id = $1) ORDER BY id"
        ))
        .bind(id)
        .fetch_all(pool)
        .await
        .map_err(db)?;
        let mut listed: Vec<(String, i64)> = Vec::with_capacity(rows.len());
        for row in rows {
            listed.push((
                row.try_get("id").map_err(internal)?,
                row.try_get("version").map_err(internal)?,
            ));
        }
        let stale: Vec<String> = {
            let checked = self.checked();
            listed
                .iter()
                .filter(|(id, version)| checked.get(id).is_none_or(|c| c.version != *version))
                .map(|(id, _)| id.clone())
                .collect()
        };
        if !stale.is_empty() {
            let rows = sqlx::query(concat!(
                "SELECT id, manifest, ",
                version_sql!(),
                " AS version FROM p_apps.apps WHERE id = ANY($1)"
            ))
            .bind(&stale)
            .fetch_all(pool)
            .await
            .map_err(db)?;
            for row in rows {
                let id: String = row.try_get("id").map_err(internal)?;
                let raw: Value = row.try_get("manifest").map_err(internal)?;
                let version: i64 = row.try_get("version").map_err(internal)?;
                self.check_row(&id, raw, version);
            }
        }
        let mut checked = self.checked();
        if id.is_none() {
            // A row deleted by hand leaves the catalogue with it.
            let present: HashSet<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
            checked.retain(|id, _| present.contains(id.as_str()));
        }
        Ok(listed
            .iter()
            .filter_map(|(id, _)| checked.get(id).and_then(|c| c.loaded.clone()))
            .collect())
    }
}

fn db(error: sqlx::Error) -> ApiError {
    ApiError::from(OneError::from(DbError::sql(error)))
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "apps plugin");
    ApiError::internal()
}

/// The `ETag` of a registered app at `version`.
fn etag(version: i64) -> String {
    format!("\"{version}\"")
}

/// A header as text (absent: `None`; not visible ASCII: refused).
fn header_text(headers: &HeaderMap, name: &HeaderName) -> ApiResult<Option<String>> {
    headers
        .get(name)
        .map(|v| {
            v.to_str()
                .map(str::to_owned)
                .map_err(|_| ApiError::invalid(format!("{name} is not visible ASCII")))
        })
        .transpose()
}

/// The write's preconditions against the row's `current` version (`None`: not registered).
/// Replacing a registered app needs `If-Match` with the `ETag` the writer read, so two staff
/// cannot silently overwrite each other's change; `If-None-Match: *` asks for a create only.
fn precondition(headers: &HeaderMap, id: &str, current: Option<i64>) -> ApiResult<()> {
    let if_match = header_text(headers, &header::IF_MATCH)?;
    let create_only =
        header_text(headers, &header::IF_NONE_MATCH)?.is_some_and(|v| v.trim() == "*");
    match (current, if_match) {
        (Some(_), _) if create_only => Err(ApiError::precondition_failed(format!(
            "app `{id}` is already registered"
        ))),
        (Some(_), None) => Err(ApiError::precondition_required(format!(
            "app `{id}` is registered: send If-Match with the ETag of GET /v1/apps/{id}/manifest, \
             so that a change made since you read it is not overwritten"
        ))),
        (Some(version), Some(tags)) => {
            let want = etag(version);
            if tags
                .split(',')
                .map(str::trim)
                .any(|t| t == "*" || t == want)
            {
                Ok(())
            } else {
                Err(ApiError::precondition_failed(format!(
                    "app `{id}` changed since it was read (its ETag is now {want}): read it again \
                     and reapply the change"
                )))
            }
        }
        (None, Some(_)) => Err(ApiError::precondition_failed(format!(
            "app `{id}` is not registered"
        ))),
        (None, None) => Ok(()),
    }
}

/// The fields of a manifest (as stored, checked or not) that decide what it can reach: its
/// repository and images, the secrets path, the routes' hosts and gate exemptions, the database.
/// The audit row keeps them before and after every write.
fn reach(raw: &Value) -> Value {
    let routes: Option<Vec<Value>> = raw.get("routes").and_then(Value::as_array).map(|routes| {
        routes
            .iter()
            .map(|r| {
                json!({
                    "name": r.get("name"),
                    "host": r.get("host"),
                    "path": r.get("path"),
                    "public_paths": r.get("public_paths"),
                    "planned": r.get("planned"),
                })
            })
            .collect()
    });
    json!({
        "repo": raw.get("repo"),
        "images": raw.get("images"),
        "secrets_path": raw.pointer("/secrets/path"),
        "routes": routes,
        "database": raw.get("database"),
    })
}

/// An app as the public catalogue shows it: no configuration, no secret paths, no database.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogEntry {
    /// The id.
    pub id: String,
    /// The product name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// `owner/name`.
    pub repo: String,
    /// SPDX expression.
    pub license: String,
    /// How it is deployed.
    pub modes: Vec<Mode>,
    /// The card.
    pub catalog: Catalog,
    /// `soon`, `beta` or `live` (the card's, `soon` when unset).
    pub status: CatalogStatus,
    /// The production address, once a route serves one.
    pub url: Option<String>,
    /// Where the manifest came from.
    pub source: Source,
}

impl CatalogEntry {
    fn of(loaded: &Loaded) -> Self {
        let app = &loaded.manifest;
        let url = app
            .served_routes(Env::Prod)
            .find(|(route, _)| route.path == "/" && !route.sse)
            .map(|(_, host)| format!("https://{host}"));
        Self {
            id: app.id.clone(),
            name: app.name.clone(),
            description: app.description.clone(),
            repo: app.repo.clone(),
            license: app.license.clone(),
            modes: app.modes.clone(),
            catalog: app.catalog.clone(),
            status: app.catalog.status.unwrap_or(CatalogStatus::Soon),
            url,
            source: loaded.source,
        }
    }
}

// ── routes ──────────────────────────────────────────────────────────────────

async fn list(State(deps): State<Deps>) -> ApiResult<Json<Vec<CatalogEntry>>> {
    let all = deps.all().await?;
    Ok(Json(
        all.iter().map(|loaded| CatalogEntry::of(loaded)).collect(),
    ))
}

async fn show(
    State(deps): State<Deps>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Json<CatalogEntry>> {
    let loaded = deps.one(&id).await?;
    Ok(Json(CatalogEntry::of(&loaded)))
}

async fn manifest(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Response> {
    deps.staff.require(&signed_in.principal, SCOPE_READ).await?;
    let loaded = deps.one(&id).await?;
    let tag = loaded.version.map(etag);
    let mut response = Json(json!({
        "source": loaded.source,
        "manifest": loaded.raw,
        "etag": tag,
    }))
    .into_response();
    if let Some(tag) = tag
        && let Ok(value) = HeaderValue::from_str(&tag)
    {
        response.headers_mut().insert(header::ETAG, value);
    }
    Ok(response)
}

#[derive(Debug, Deserialize)]
struct RenderQuery {
    env: String,
    /// Production's image digests, `<role>=sha256:…`, comma-separated: this route reads no
    /// repository, so it has none to keep.
    #[serde(default)]
    digest: Option<String>,
}

async fn rendered(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<RenderQuery>,
) -> ApiResult<Json<Value>> {
    deps.staff.require(&signed_in.principal, SCOPE_READ).await?;
    let env =
        Env::parse(&query.env).ok_or_else(|| ApiError::invalid("env is dev, stage or prod"))?;
    let digests: Vec<&str> = query
        .digest
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .filter(|one| !one.trim().is_empty())
        .collect();
    if env != Env::Prod && !digests.is_empty() {
        return Err(ApiError::invalid(pins::PROD_ONLY));
    }
    let repo = deps.repo()?;
    let loaded = deps.one(&id).await?;
    let files = Pins::default()
        .with(&loaded.manifest, &digests)
        .and_then(|pins| render::render(&loaded.manifest, env, repo, &pins))
        .map_err(ApiError::invalid)?;
    Ok(Json(json!({ "env": env, "files": files })))
}

/// Spec 021's render of a served app for a `GitOps` target with the `fleet-v1` layout (spec 028 /
/// H07): the same files `GET /v1/apps/{id}/render` and `ever-one apps render` give.
struct Fleet(Deps);

#[async_trait]
impl ever_one_resources_api::fleet::FleetRenderer for Fleet {
    async fn files(
        &self,
        app: &str,
        env: &str,
        folder: &BTreeMap<String, String>,
    ) -> Result<Option<BTreeMap<String, String>>, OneError> {
        let env = Env::parse(env)
            .ok_or_else(|| OneError::Invalid(format!("`{env}` is not dev, stage or prod")))?;
        let repo = self
            .0
            .repo
            .clone()
            .ok_or_else(|| OneError::Invalid(NO_REPO.to_owned()))?;
        let loaded = match self.0.directory.get(app) {
            Some(loaded) => Some(Arc::clone(loaded)),
            None => self
                .0
                .registered(Some(app))
                .await
                .map_err(|e| OneError::Internal(e.detail))?
                .into_iter()
                .next(),
        };
        let Some(loaded) = loaded else {
            return Ok(None);
        };
        let pins = match env {
            Env::Prod => Pins::read(&loaded.manifest, folder).map_err(OneError::Invalid)?,
            Env::Dev | Env::Stage => Pins::default(),
        };
        render::render(&loaded.manifest, env, &repo, &pins)
            .map(Some)
            .map_err(OneError::Invalid)
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one transaction, read top to bottom: lock, precondition, conflicts, write, audit"
)]
async fn register(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<(StatusCode, [(HeaderName, String); 1], Json<CatalogEntry>)> {
    deps.staff
        .require(&signed_in.principal, SCOPE_MANAGE)
        .await?;
    if body.len() > MAX_MANIFEST_BYTES {
        return Err(ApiError::invalid("a manifest is at most 256 KiB"));
    }
    let text = std::str::from_utf8(&body).map_err(|_| ApiError::invalid("not UTF-8"))?;
    let manifest = validate::parse_manifest(text).map_err(|problems| {
        ApiError::invalid(
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        )
    })?;
    if manifest.id != id {
        return Err(ApiError::invalid(format!(
            "the manifest's id `{}` is not the path's `{id}`",
            manifest.id
        )));
    }
    if deps.directory.contains_key(&id) {
        return Err(ApiError::conflict(
            "this app comes from the configured directory: change its file instead",
        ));
    }
    let raw: Value = serde_json::from_str(text).map_err(internal)?;
    let sha256 = hex::encode(Sha256::digest(body.as_ref()));
    let pool = deps.pool()?;
    let mut tx = pool.begin().await.map_err(internal)?;
    // One registration at a time (reads are not blocked): the checks below read every other app
    // and this one's version, and must still hold when the write commits.
    sqlx::query("LOCK TABLE p_apps.apps IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    let rows = sqlx::query(concat!(
        "SELECT id, manifest, ",
        version_sql!(),
        " AS version FROM p_apps.apps"
    ))
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    let mut current: Option<(Value, i64)> = None;
    let mut others: Vec<Arc<Loaded>> = Vec::new();
    for row in rows {
        let row_id: String = row.try_get("id").map_err(internal)?;
        let row_raw: Value = row.try_get("manifest").map_err(internal)?;
        let version: i64 = row.try_get("version").map_err(internal)?;
        if row_id == id {
            current = Some((row_raw, version));
        } else if let Some(loaded) = deps.check_row(&row_id, row_raw, version) {
            others.push(loaded);
        }
    }
    precondition(&headers, &id, current.as_ref().map(|(_, v)| *v))?;
    let mut loaded_apps = deps.directory_manifests();
    loaded_apps.extend(others.iter().map(|l| &l.manifest));
    let problems = validate::conflicts(&manifest, &loaded_apps);
    if !problems.is_empty() {
        return Err(ApiError::conflict(
            problems
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    let row = sqlx::query(concat!(
        "INSERT INTO p_apps.apps (id, manifest, registered_by, updated_at)
         VALUES ($1, $2, $3, clock_timestamp())
         ON CONFLICT (id) DO UPDATE SET manifest = EXCLUDED.manifest,
             registered_by = EXCLUDED.registered_by, updated_at = clock_timestamp()
         RETURNING (xmax = 0) AS created, ",
        version_sql!(),
        " AS version"
    ))
    .bind(&id)
    .bind(&raw)
    .bind(signed_in.account.to_string())
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    let created: bool = row.try_get("created").map_err(internal)?;
    let version: i64 = row.try_get("version").map_err(internal)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(
            &signed_in.principal,
            if created {
                "apps.registered"
            } else {
                "apps.updated"
            },
        )
        .target(format!("app:{id}"))
        .data(json!({
            "name": manifest.name,
            "repo": manifest.repo,
            "sha256": sha256,
            "version": version,
            "before": current.as_ref().map(|(before, _)| reach(before)),
            "after": reach(&raw),
        })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(internal)?;
    // Checked on write: the catalogue serves this version without checking it again.
    let loaded = Arc::new(Loaded {
        manifest,
        raw,
        source: Source::Registered,
        version: Some(version),
    });
    deps.checked().insert(
        id,
        Checked {
            version,
            loaded: Some(Arc::clone(&loaded)),
        },
    );
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        [(header::ETAG, etag(version))],
        Json(CatalogEntry::of(&loaded)),
    ))
}

/// The plugin.
#[derive(Default)]
pub struct AppsPlugin {
    deps: OnceLock<Deps>,
}

impl AppsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AppsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_apps",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        Settings::parse(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "dir": {
                    "type": "string",
                    "description": "A directory of app manifests (*.app.json, ever-app.json, app.json), read at boot."
                },
                "gitops_repo": {
                    "type": "string",
                    "description": "The deployment repository's Git URL, as Argo CD knows it: where a fleet-v1 render's applications point. Unset, renders are refused."
                },
                "gitops_write_back_secret": {
                    "type": "string",
                    "description": "The Image Updater's write-back credentials in dev and stage, <namespace>/<secret>. Unset, it writes back with the credentials Argo CD holds for the repository."
                }
            }
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = Settings::parse(cx.config())?;
        let directory = match &settings.dir {
            Some(dir) => load_dir(dir).map_err(|e| PluginError::config(MANIFEST.id, e))?,
            None => BTreeMap::new(),
        };
        if !directory.is_empty() {
            tracing::info!(
                apps = %directory.keys().cloned().collect::<Vec<_>>().join(", "),
                "apps: manifests loaded from the configured directory"
            );
        }
        let directory = directory
            .into_iter()
            .map(|(id, (manifest, raw))| {
                let loaded = Loaded {
                    manifest,
                    raw,
                    source: Source::Directory,
                    version: None,
                };
                (id, Arc::new(loaded))
            })
            .collect();
        let r = cx.resources();
        // Spec 022 decision 19: App manifests import as resources (and export back).
        if let Some(formats) = r.get::<ever_one_resources_api::ManifestFormats>() {
            formats.register(Arc::new(v2::AppFormat));
            formats.register(Arc::new(compose::ComposeFormat));
        }
        let deps = Deps {
            pool: r.get::<PgPool>(),
            staff: r.get::<Staff>().unwrap_or_default(),
            directory: Arc::new(directory),
            repo: settings.repo().map(Arc::new),
            checked: Arc::new(Mutex::new(HashMap::new())),
        };
        // Spec 028 / H07: a `GitOps` target with the `fleet-v1` layout proposes this render.
        if let Some(fleet) = r.get::<ever_one_resources_api::fleet::FleetApps>() {
            fleet
                .install(Arc::new(Fleet(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for AppsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list))
            .route("/{id}", get(show).put(register))
            .route("/{id}/manifest", get(manifest))
            .route("/{id}/render", get(rendered))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use ever_one_plugin_api::Plugin as _;
    use serde_json::{Value, json};

    use super::{
        AppsPlugin, MANIFEST, Settings, etag, is_manifest_file, load_dir, precondition, reach,
    };

    /// A fresh, empty folder under the system's temporary directory.
    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "ever-one-apps-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn example() -> Value {
        let text = std::fs::read_to_string(repo("examples/apps/acme-shop.app.json")).expect("read");
        serde_json::from_str(&text).expect("JSON")
    }

    /// A `fleet-v1` render names only the repository the installation configured: none is built
    /// in, and an empty one is refused at boot.
    #[test]
    fn the_deployment_repository_comes_from_the_settings() {
        assert!(Settings::parse(&json!({})).unwrap().repo().is_none());
        assert!(Settings::parse(&json!({ "gitops_repo": "  " })).is_err());
        let repo = Settings::parse(&json!({
            "gitops_repo": "https://git.example.com/acme/deploy.git",
            "gitops_write_back_secret": "argocd/deploy-creds",
        }))
        .unwrap()
        .repo()
        .unwrap();
        assert_eq!(repo.url, "https://git.example.com/acme/deploy.git");
        assert_eq!(
            repo.write_back_secret.as_deref(),
            Some("argocd/deploy-creds")
        );
    }

    /// Spec 028 A-H07-3: the render lives in `ever-one-k8s-render`; through this plugin's own
    /// checks and its re-export (`apps::render`), Acme Shop renders the committed fixture, file
    /// for file. (The render's own tests live with it; this one guards the re-export.)
    #[test]
    fn the_checked_manifest_still_renders_the_committed_fixture() {
        let text = std::fs::read_to_string(repo("examples/apps/acme-shop.app.json")).expect("read");
        let app = crate::validate::parse_manifest(&text).unwrap_or_else(|p| panic!("{p:#?}"));
        let repository = crate::render::Repo::example();
        let rendered =
            crate::render::render_all(&app, &repository, &crate::pins::Pins::example(&app))
                .expect("pinned");
        assert!(rendered.len() > 10, "the render writes every environment");
        let root = repo("examples/apps/rendered/acme-shop");
        for (path, want) in &rendered {
            let have = std::fs::read_to_string(root.join(path))
                .unwrap_or_else(|e| panic!("{path}: {e}"))
                .replace("\r\n", "\n");
            assert_eq!(&have, want, "{path} differs from the committed fixture");
        }
        // The control: a changed manifest does not render the fixture.
        let mut doc = example();
        doc["processes"][0]["replicas"] = json!({ "dev": 9, "stage": 9, "prod": 9 });
        let changed = crate::validate::check_manifest(&doc).unwrap_or_else(|p| panic!("{p:#?}"));
        assert_ne!(
            crate::render::render_all(&changed, &repository, &crate::pins::Pins::example(&changed))
                .expect("pinned"),
            rendered
        );
    }

    #[test]
    fn the_loader_reads_the_names_an_app_keeps_its_manifest_under() {
        for name in ["acme-shop.app.json", "ever-app.json", "app.json"] {
            assert!(is_manifest_file(name), "{name}");
        }
        for name in [
            "app.json.bak",
            "package.json",
            "ever-app.yaml",
            "myapp.json",
        ] {
            assert!(!is_manifest_file(name), "{name}");
        }
        // Acme Shop keeps its manifest as `deploy/ever-one/app.json`.
        let dir = scratch("app-json");
        std::fs::write(dir.join("app.json"), example().to_string()).expect("write");
        let apps = load_dir(&dir).expect("app.json loads");
        assert!(apps.contains_key("acme-shop"), "{:?}", apps.keys());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_directory_apps_that_claim_one_host_fail_the_load() {
        let dir = scratch("claims");
        std::fs::write(dir.join("acme-shop.app.json"), example().to_string()).expect("write");
        let mut other = example();
        other["id"] = json!("acme-tips");
        for env in ["dev", "stage", "prod"] {
            other["database"]["name"][env] = json!(format!("acme_tips_{env}"));
        }
        std::fs::write(dir.join("acme-tips.app.json"), other.to_string()).expect("write");
        let error = load_dir(&dir).unwrap_err();
        assert!(error.contains("acme-tips.app.json: /repo: `acme/shop` is already the repository of app `acme-shop`"), "{error}");
        assert!(
            error.contains("`shop.example.com` is already a host of app `acme-shop`"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(name, HeaderValue::from_str(value).expect("a header value"));
        }
        map
    }

    fn status(result: Result<(), ever_one_http_api::ApiError>) -> StatusCode {
        result.map_or_else(|e| e.status_code(), |()| StatusCode::OK)
    }

    #[test]
    fn a_replace_must_name_the_version_it_read() {
        let none = headers(&[]);
        let read = etag(1_700_000_000_000_001);
        let current = Some(1_700_000_000_000_001);
        // Creating needs nothing; `If-None-Match: *` is a create-only.
        assert_eq!(status(precondition(&none, "x", None)), StatusCode::OK);
        let create_only = headers(&[(header::IF_NONE_MATCH, "*")]);
        assert_eq!(
            status(precondition(&create_only, "x", None)),
            StatusCode::OK
        );
        assert_eq!(
            status(precondition(&create_only, "x", current)),
            StatusCode::PRECONDITION_FAILED
        );
        // Replacing needs the ETag read; a stale one, or a weak one, is refused.
        assert_eq!(
            status(precondition(&none, "x", current)),
            StatusCode::PRECONDITION_REQUIRED
        );
        let fresh = headers(&[(header::IF_MATCH, read.as_str())]);
        assert_eq!(status(precondition(&fresh, "x", current)), StatusCode::OK);
        assert_eq!(
            status(precondition(&fresh, "x", Some(1_700_000_000_000_002))),
            StatusCode::PRECONDITION_FAILED
        );
        let weak = format!("W/{read}");
        let weak = headers(&[(header::IF_MATCH, weak.as_str())]);
        assert_eq!(
            status(precondition(&weak, "x", current)),
            StatusCode::PRECONDITION_FAILED
        );
        let listed = format!("\"7\", {read}");
        let listed = headers(&[(header::IF_MATCH, listed.as_str())]);
        assert_eq!(status(precondition(&listed, "x", current)), StatusCode::OK);
        let any = headers(&[(header::IF_MATCH, "*")]);
        assert_eq!(status(precondition(&any, "x", current)), StatusCode::OK);
        // An If-Match on an app that is not registered names a version that does not exist.
        assert_eq!(
            status(precondition(&fresh, "x", None)),
            StatusCode::PRECONDITION_FAILED
        );
    }

    #[test]
    fn the_audit_keeps_what_a_manifest_can_reach() {
        let fields = reach(&example());
        assert_eq!(fields["repo"], "acme/shop");
        assert_eq!(
            fields["secrets_path"]["prod"],
            "github/acme/shop/env/main/secrets"
        );
        assert_eq!(fields["database"]["name"]["prod"], "acme_shop_prod");
        assert_eq!(fields["images"]["server"], "ghcr.io/ever-co/shop-server");
        assert_eq!(fields["routes"][0]["host"]["prod"], "shop.example.com");
        assert_eq!(fields["routes"][0]["public_paths"][0], "/hooks/stripe");
        // Configuration values are not copied into the audit log.
        assert!(!fields.to_string().contains("ACME_SHOP_"), "{fields}");
        // A stored row that no longer passes the checks still has its fields recorded.
        assert_eq!(reach(&json!({ "repo": "x/y" }))["repo"], "x/y");
    }

    fn repo(path: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join(path)
    }

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(MANIFEST.id.is_valid());
        let set = AppsPlugin::new().migrations().expect("owns a schema");
        assert_eq!(set.schema, MANIFEST.id.schema_name());
        assert!(set.is_well_ordered());
    }

    #[test]
    fn the_configuration_is_checked() {
        let plugin = AppsPlugin::new();
        assert!(plugin.configure(&json!(null)).is_ok());
        assert!(plugin.configure(&json!({ "dir": "examples/apps" })).is_ok());
        assert!(plugin.configure(&json!({ "directory": "x" })).is_err());
    }

    #[test]
    fn the_examples_directory_loads_and_a_bad_manifest_fails_the_load() {
        let apps = load_dir(&repo("examples/apps")).expect("examples/apps loads");
        assert!(apps.contains_key("acme-shop"), "{:?}", apps.keys());
        let error = load_dir(&repo("crates/plugins/apps/fixtures/bad")).unwrap_err();
        assert!(error.contains("unknown-field.app.json"), "{error}");
        assert!(error.contains("unknown field `colour`"), "{error}");
        assert!(error.contains("no process named `api`"), "{error}");
        assert!(load_dir(&repo("does/not/exist")).is_err());
    }
}
