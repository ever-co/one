//! The automatic checks of production routes (spec 037 / H16 decision 30): every
//! public HTTP route of a base resource in an environment of kind `production` that runs a
//! release gets an `http` check of `https://<its generated host><its path>`, plus the readiness
//! path of the process it reaches when that probe is http on the route's port.
//!
//! - The resources and their workloads come from the `ResourceCatalog` slot, the hosts from the
//!   `EdgeNames` slot (read without allocating one: a route without a host yet gets no check yet).
//! - A route is public when it asks for no sign-in and allows every client address.
//! - The checks are `auto` rows keyed `<resource>/<route>`. [`reconcile`] adds the missing ones,
//!   moves a changed URL and deletes the ones whose route, resource or production environment
//!   went, or whose resource is opted out; it never changes what a team set (interval, threshold,
//!   enabled). The job [`SWEEP_JOB`] reconciles every live workspace every 10 minutes.

use std::collections::{BTreeMap, HashSet};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload::{ProbeKind, Route, RouteAuth, Workload};
use ever_one_edge_api::RouteOwner;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_resources_api::model::EnvironmentKind;
use ever_one_resources_api::slots::CatalogScope;
use serde_json::{Value, json};
use sqlx::Row;

use super::check::{Http, Kind, MAX_CHECKS, Method, Target};
use crate::Deps;

/// The job that reconciles every workspace's automatic checks.
pub(crate) const SWEEP_JOB: &str = "observe.uptime_auto";

/// Whether a route answers anyone: no sign-in and no address list.
#[must_use]
pub fn public(route: &Route) -> bool {
    matches!(route.auth, RouteAuth::None) && route.ip_allow.is_empty()
}

/// Whether `path` lies under the route prefix `prefix`.
fn under(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// The path a check of `route` asks for: the readiness path of the process it reaches, seen from
/// outside, when that probe is http on the route's port; else the route's own path.
#[must_use]
pub fn path_of(route: &Route, workload: &Workload) -> String {
    let base = if route.path.is_empty() {
        "/".to_owned()
    } else {
        route.path.clone()
    };
    let probe = workload
        .processes
        .iter()
        .find(|p| p.name == route.process)
        .and_then(|p| p.probes.readiness.as_ref())
        .filter(|r| r.kind == ProbeKind::Http && r.port.as_deref() == Some(route.port.as_str()))
        .and_then(|r| r.path.as_deref());
    let Some(probe) = probe.filter(|p| p.starts_with('/')) else {
        return base;
    };
    // What the process sees is the add prefix, then the request's path (less the route's prefix
    // when it is stripped).
    let inner = match route.add_prefix.as_deref().map(|a| a.trim_end_matches('/')) {
        Some(added) if !added.is_empty() => match probe.strip_prefix(added) {
            Some("") => "/",
            Some(rest) if rest.starts_with('/') => rest,
            _ => return base,
        },
        _ => probe,
    };
    if route.strip_prefix {
        format!("{}{inner}", base.trim_end_matches('/'))
    } else if under(inner, &base) {
        inner.to_owned()
    } else {
        base
    }
}

/// One automatic check as the sweep wants it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// The project.
    pub project: String,
    /// The resource.
    pub resource: String,
    /// The check's name.
    pub name: String,
    /// The URL.
    pub url: String,
}

/// `<resource name>/<route> (auto)`, cut to 100 characters.
fn name_of(resource: &str, route: &str) -> String {
    let mut name = format!("{resource}/{route} (auto)");
    if name.len() > 100 {
        let mut end = 100;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

/// What a sweep of one workspace did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// Checks made.
    pub added: u64,
    /// Checks whose URL moved.
    pub moved: u64,
    /// Checks deleted.
    pub removed: u64,
}

/// The automatic checks `workspace` should have, keyed `<resource>/<route>`; `None` when the
/// catalog or the names are not installed (nothing is then changed).
///
/// # Errors
/// The slots' and the database's failures.
pub(crate) async fn wanted(
    deps: &Deps,
    workspace: WorkspaceId,
) -> Result<Option<BTreeMap<String, Wanted>>, OneError> {
    if !deps.catalog.is_installed() {
        return Ok(None);
    }
    let off: HashSet<String> = sqlx::query_scalar(
        "SELECT resource_id FROM p_observe.uptime_auto_off WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?
    .into_iter()
    .collect();
    let mut out = BTreeMap::new();
    for r in deps
        .catalog
        .resources(workspace, CatalogScope::Workspace)
        .await?
    {
        if r.environment_kind != EnvironmentKind::Production
            || !r.ref_key.is_empty()
            || off.contains(&r.id)
        {
            continue;
        }
        let Some(release) = r.current_release_id.as_deref() else {
            continue;
        };
        let Some(release) = deps.catalog.release(workspace, release).await? else {
            continue;
        };
        for route in release.workload.routes.iter().filter(|route| public(route)) {
            let owner = RouteOwner {
                workspace,
                project: r.project_id.clone(),
                environment: r.environment_id.clone(),
                resource: r.id.clone(),
                instance: None,
                route: route.name.clone(),
            };
            let host = match deps.names.generated_host(&owner).await {
                Ok(Some(host)) => host,
                Ok(None) => continue,
                // Without the `domains` plugin no route has a host: nothing changes.
                Err(OneError::NotConfigured(_)) => return Ok(None),
                Err(e) => return Err(e),
            };
            out.insert(
                format!("{}/{}", r.id, route.name),
                Wanted {
                    project: r.project_id.clone(),
                    resource: r.id.clone(),
                    name: name_of(&r.name, &route.name),
                    url: format!("https://{host}{}", path_of(route, &release.workload)),
                },
            );
        }
    }
    Ok(Some(out))
}

/// Brings `workspace`'s automatic checks in line with [`wanted`].
///
/// # Errors
/// The slots' and the database's failures.
pub(crate) async fn reconcile(deps: &Deps, workspace: WorkspaceId) -> Result<Swept, OneError> {
    let Some(mut wanted) = wanted(deps, workspace).await? else {
        return Ok(Swept::default());
    };
    let mut swept = Swept::default();
    let rows = sqlx::query(
        "SELECT id, auto_key, config->>'url' AS url FROM p_observe.uptime_checks
          WHERE workspace_id = $1 AND auto",
    )
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    for row in rows {
        let id: String = row.try_get("id").map_err(crate::pg)?;
        let key: Option<String> = row.try_get("auto_key").map_err(crate::pg)?;
        let url: Option<String> = row.try_get("url").map_err(crate::pg)?;
        match key.and_then(|k| wanted.remove(&k)) {
            None => {
                sqlx::query("DELETE FROM p_observe.uptime_checks WHERE id = $1")
                    .bind(&id)
                    .execute(&deps.pool)
                    .await
                    .map_err(crate::pg)?;
                swept.removed += 1;
            }
            Some(w) if url.as_deref() != Some(w.url.as_str()) => {
                let kind = http(&w.url);
                sqlx::query(
                    "UPDATE p_observe.uptime_checks
                        SET target = $2, config = $3, updated_at = now() WHERE id = $1",
                )
                .bind(&id)
                .bind(kind.target())
                .bind(kind.config())
                .execute(&deps.pool)
                .await
                .map_err(crate::pg)?;
                swept.moved += 1;
            }
            Some(_) => {}
        }
    }
    if wanted.is_empty() {
        return Ok(swept);
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_observe.uptime_checks WHERE workspace_id = $1")
            .bind(workspace.to_string())
            .fetch_one(&deps.pool)
            .await
            .map_err(crate::pg)?;
    let room = u64::try_from(MAX_CHECKS - count).unwrap_or(0);
    if room < wanted.len() as u64 {
        tracing::warn!(%workspace, room, wanted = wanted.len(),
            "observe: the workspace is at its uptime check quota; some automatic checks wait");
    }
    for (key, w) in wanted.into_iter().take(usize::try_from(room).unwrap_or(0)) {
        let kind = http(&w.url);
        let id = format!("upc_{}", ulid::Ulid::new().to_string().to_lowercase());
        swept.added += sqlx::query(
            "INSERT INTO p_observe.uptime_checks (id, workspace_id, project_id, resource_id, name,
                    kind, target, config, auto, auto_key)
             VALUES ($1, $2, $3, $4, $5, 'http', $6, $7, true, $8)
             ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(workspace.to_string())
        .bind(&w.project)
        .bind(&w.resource)
        .bind(&w.name)
        .bind(kind.target())
        .bind(kind.config())
        .bind(&key)
        .execute(&deps.pool)
        .await
        .map_err(crate::pg)?
        .rows_affected();
    }
    if swept.added > 0 {
        super::run(deps, workspace).await;
    }
    Ok(swept)
}

fn http(url: &str) -> Kind {
    Kind::Probe(Target::Http(Http {
        url: url.to_owned(),
        method: Method::Get,
        expect: "200-399".into(),
        contains: None,
        not_contains: None,
    }))
}

/// `observe.uptime_auto` (every 10 minutes): every live workspace's automatic checks.
pub(crate) struct Sweep(pub(crate) Deps);

#[async_trait]
impl JobHandler for Sweep {
    fn kind(&self) -> &'static str {
        SWEEP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match sweep(&self.0).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

async fn sweep(deps: &Deps) -> Result<(), OneError> {
    if !deps.catalog.is_installed() {
        return Ok(());
    }
    let workspaces: Vec<String> =
        sqlx::query_scalar("SELECT id FROM one_workspaces WHERE deleted_at IS NULL")
            .fetch_all(&deps.pool)
            .await
            .map_err(crate::pg)?;
    for w in workspaces {
        let Ok(workspace) = w.parse::<WorkspaceId>() else {
            continue;
        };
        match reconcile(deps, workspace).await {
            Ok(s) if s != Swept::default() => {
                tracing::info!(%workspace, added = s.added, moved = s.moved, removed = s.removed,
                    "observe: automatic uptime checks reconciled");
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(%workspace, error = %e, "observe: automatic uptime checks not reconciled");
            }
        }
    }
    Ok(())
}

/// The fields an automatic check's event adds: it watches a production route.
#[must_use]
pub fn event_facts() -> Value {
    json!({ "environment_kind": "production" })
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::{Probe, ProbeKind, Route, RouteAuth, Workload};
    use serde_json::json;

    use super::{name_of, path_of, public};

    fn workload(probe: Option<(&str, &str)>) -> Workload {
        let digest = "a".repeat(64);
        let mut w: Workload = serde_json::from_value(json!({
            "processes": [{
                "name": "web",
                "image": { "registry": "ghcr.io", "repository": "acme/shop", "digest": format!("sha256:{digest}") },
            }],
            "routes": [{ "name": "web", "process": "web", "port": "http" }],
        }))
        .unwrap();
        if let Some((port, path)) = probe {
            w.processes[0].probes.readiness = Some(Probe {
                kind: ProbeKind::Http,
                port: Some(port.into()),
                path: Some(path.into()),
                ..serde_json::from_value(json!({ "kind": "tcp" })).unwrap()
            });
        }
        w
    }

    fn route(path: &str, strip: bool, add: Option<&str>) -> Route {
        let mut r = workload(None).routes.remove(0);
        r.path = path.into();
        r.strip_prefix = strip;
        r.add_prefix = add.map(Into::into);
        r
    }

    #[test]
    fn a_check_asks_for_the_readiness_path_as_seen_from_outside() {
        let ready = workload(Some(("http", "/healthz")));
        assert_eq!(path_of(&route("/", false, None), &ready), "/healthz");
        // Not under a route that keeps its prefix: the route's own path.
        assert_eq!(path_of(&route("/api", false, None), &ready), "/api");
        let under = workload(Some(("http", "/api/healthz")));
        assert_eq!(path_of(&route("/api", false, None), &under), "/api/healthz");
        // A stripped prefix comes back in front.
        assert_eq!(path_of(&route("/api", true, None), &ready), "/api/healthz");
        // An added prefix is taken off what the process sees.
        let added = workload(Some(("http", "/v1/healthz")));
        assert_eq!(
            path_of(&route("/api", true, Some("/v1")), &added),
            "/api/healthz"
        );
        assert_eq!(path_of(&route("/api", true, Some("/v2")), &added), "/api");
        // Another port's, or no, readiness probe: the route's path.
        assert_eq!(
            path_of(
                &route("/", false, None),
                &workload(Some(("admin", "/healthz")))
            ),
            "/"
        );
        assert_eq!(path_of(&route("/", false, None), &workload(None)), "/");
    }

    #[test]
    fn only_open_routes_are_checked_and_names_fit() {
        let mut r = route("/", false, None);
        assert!(public(&r));
        r.ip_allow = vec!["203.0.113.0/24".into()];
        assert!(!public(&r));
        r.ip_allow.clear();
        r.auth = RouteAuth::Platform { roles: Vec::new() };
        assert!(!public(&r), "a gated route is not checked");
        assert_eq!(name_of("shop", "web"), "shop/web (auto)");
        assert!(name_of(&"x".repeat(120), "web").len() <= 100);
    }
}
