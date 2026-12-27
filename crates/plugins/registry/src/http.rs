//! The REST surface under `/v1/registry` (spec 032 decision 35). Each route is one action of
//! [`crate::actions`], run with the action's own permission and schema check.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, COOKIE, WWW_AUTHENTICATE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use ever_one_core::{Authorizer as _, OneError, Principal};
use ever_one_http_api::{ApiError, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::Deps;
use crate::token::{self, Role};

/// `(method, path under /v1/registry, action)` of every route.
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/registries", "registry.list"),
    ("post", "/registries", "registry.create"),
    ("get", "/registries/{registry}", "registry.get"),
    ("patch", "/registries/{registry}", "registry.update"),
    ("delete", "/registries/{registry}", "registry.delete"),
    ("post", "/registries/{registry}/test", "registry.test"),
    ("get", "/registries/{registry}/tags", "registry.tags"),
    ("get", "/keys/{workspace}", "registry.keys"),
];

#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) deps: Deps,
    pub(crate) actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

type Answer<T> = Result<T, ApiError>;

impl Http {
    async fn run(&self, principal: &Principal, name: &str, input: Value) -> Answer<Value> {
        let action = self
            .actions
            .get(name)
            .ok_or_else(|| ApiError::from(OneError::not_found(format!("action `{name}`"))))?;
        let access = Access::require(
            &self.deps.pool,
            &self.deps.tenancy,
            principal,
            action.permission(),
        )
        .await?;
        ever_one_plugin_api::schema::validate(&action.input_schema(), &input)
            .map_err(|why| ApiError::from(OneError::invalid(why)))?;
        Ok(action
            .run(
                &ActionContext {
                    principal: access.principal,
                    workspace: access.workspace,
                },
                input,
            )
            .await?)
    }
}

/// A body with the path's registry id added.
fn with_registry(body: Value, registry: String) -> Value {
    let mut map = match body {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    map.insert("registry".into(), Value::String(registry));
    Value::Object(map)
}

async fn list(State(h): State<Http>, CurrentPrincipal(p): CurrentPrincipal) -> Answer<Json<Value>> {
    h.run(&p, "registry.list", json!({})).await.map(Json)
}

async fn create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> Answer<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "registry.create", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn show(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "registry.get", json!({ "registry": id }))
        .await
        .map(Json)
}

async fn update(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer<Json<Value>> {
    h.run(&p, "registry.update", with_registry(body, id))
        .await
        .map(Json)
}

async fn remove(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "registry.delete", json!({ "registry": id }))
        .await
        .map(Json)
}

async fn test(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "registry.test", json!({ "registry": id }))
        .await
        .map(Json)
}

/// `GET /registries/{registry}/tags?repository=…&after=…&limit=…`.
async fn tags(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<std::collections::BTreeMap<String, String>>,
) -> Answer<Json<Value>> {
    let mut input = json!({ "registry": id });
    for key in ["repository", "after"] {
        if let Some(v) = q.get(key) {
            input[key] = json!(v);
        }
    }
    if let Some(limit) = q.get("limit") {
        let n: u64 = limit
            .parse()
            .map_err(|_| ApiError::invalid("`limit` is a number of tags"))?;
        input["limit"] = json!(n);
    }
    h.run(&p, "registry.tags", input).await.map(Json)
}

async fn keys(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(workspace): Path<String>,
) -> Answer<Json<Value>> {
    h.run(&p, "registry.keys", json!({ "workspace": workspace }))
        .await
        .map(Json)
}

/// The password of a `Basic` credential (`docker login` sends the API key as the password).
fn basic_password(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let password = decoded.split_once(':')?.1;
    (!password.is_empty()).then(|| password.to_owned())
}

/// 401 with the challenge `docker login` answers with a `Basic` credential.
fn sign_in_required() -> Response {
    let mut response = ApiError::unauthenticated().into_response();
    response.headers_mut().insert(
        WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Ever One registry\""),
    );
    response
}

/// `GET /v1/registry/token?service=…&scope=…` ([`crate::token`]): a personal API key, as the
/// `Basic` password or a `Bearer` credential, gets a token for the repositories it may use.
async fn issue_token(
    State(h): State<Http>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Query(params): Query<Vec<(String, String)>>,
    parts: Parts,
) -> Response {
    match token_answer(&h, principal, &params, &parts).await {
        Ok(Some(body)) => Json(body).into_response(),
        Ok(None) => sign_in_required(),
        Err(e) => e.into_response(),
    }
}

/// The token's body; `None` when no API key signed in.
async fn token_answer(
    h: &Http,
    principal: Principal,
    params: &[(String, String)],
    parts: &Parts,
) -> Result<Option<Value>, ApiError> {
    let Some(signer) = h.deps.token_key.as_deref() else {
        return Err(ApiError::not_configured(
            "the built-in registry's token server has no key: set ONE_REGISTRY_TOKEN_KEY",
        ));
    };
    let service = params
        .iter()
        .find(|(k, _)| k == "service")
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty() && v.len() <= 300)
        .ok_or_else(|| ApiError::invalid("`service` names the registry the token is for"))?;
    let asked: Vec<&str> = params
        .iter()
        .filter(|(k, _)| k == "scope")
        .flat_map(|(_, v)| v.split(' '))
        .filter(|s| !s.is_empty())
        .collect();
    if asked.len() > token::MAX_SCOPES {
        return Err(ApiError::invalid(format!(
            "at most {} scopes in one request",
            token::MAX_SCOPES
        )));
    }
    // Basic is read here only, never by the identity layer: the key is checked as a
    // Bearer one would be (paused, networks, rate), and a cookie never counts.
    let principal = match basic_password(&parts.headers) {
        Some(password) => {
            let Ok(bearer) = HeaderValue::from_str(&format!("Bearer {password}")) else {
                return Ok(None);
            };
            let mut as_bearer = parts.clone();
            as_bearer.headers.remove(COOKIE);
            as_bearer.headers.insert(AUTHORIZATION, bearer);
            h.deps.resolver.resolve_or_refuse(&as_bearer).await?
        }
        None => principal,
    };
    let Principal::ApiKey {
        account, workspace, ..
    } = &principal
    else {
        return Ok(None);
    };
    let role = role(h, &principal, *workspace).await?;
    let namespace = crate::store::builtin_namespace(&h.deps.pool).await?;
    let prefix = token::workspace_prefix(namespace.as_deref(), *workspace);
    let access: Vec<_> = asked
        .iter()
        .filter_map(|s| token::parse_scope(s))
        .filter_map(|s| token::granted(&s, &prefix, role))
        .collect();
    let now = OffsetDateTime::now_utc();
    let jti = ever_one_resources_api::ids::new_id("tok");
    let claims = token::claims(&account.to_string(), service, &access, now, &jti);
    let token = signer.jwt(&claims).map_err(|e| {
        tracing::error!(error = %e, "registry token: signing failed");
        ApiError::internal()
    })?;
    Ok(Some(json!({
        "token": token,
        "access_token": token,
        "expires_in": token::TTL.as_secs(),
        "issued_at": now.format(&Rfc3339).unwrap_or_default(),
    })))
}

/// What the key's role allows in its workspace's repositories.
async fn role(
    h: &Http,
    principal: &Principal,
    workspace: ever_one_core::WorkspaceId,
) -> Result<Role, ApiError> {
    for (permission, role) in [("registry:push", Role::Push), ("registry:read", Role::Read)] {
        match h
            .deps
            .tenancy
            .authorize(principal, workspace, permission)
            .await
        {
            Ok(()) => return Ok(role),
            Err(OneError::Forbidden(_) | OneError::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Role::None)
}

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/token", get(issue_token))
        .route("/registries", get(list).post(create))
        .route(
            "/registries/{registry}",
            get(show).patch(update).delete(remove),
        )
        .route("/registries/{registry}/test", post(test))
        .route("/registries/{registry}/tags", get(tags))
        .route("/keys/{workspace}", get(keys))
        .with_state(h)
}

/// The `OpenAPI` fragment: one operation per route; a body is the action's schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let mut schema = action.input_schema();
        let mut params = Vec::new();
        for param in ["registry", "workspace"] {
            if !path.contains(&format!("{{{param}}}")) {
                continue;
            }
            params.push(json!({ "name": param, "in": "path", "required": true, "schema": { "type": "string" } }));
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.remove(param);
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|r| r != param);
            }
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["registry"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "201": { "description": "Created." },
                "400": { "description": "Invalid input." },
                "403": { "description": "Missing permission, or the built-in registry (a workspace cannot change it)." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "A registry of the workspace already has that name." }
            }
        });
        if matches!(*method, "post" | "patch") && *name != "registry.test" {
            operation["requestBody"] = json!({ "required": true, "content": { "application/json": { "schema": schema } } });
        } else if *method == "get" {
            // A read's other inputs are query parameters (`registry.tags`).
            let required: Vec<Value> = schema["required"].as_array().cloned().unwrap_or_default();
            if let Some(props) = schema["properties"].as_object() {
                let query: Vec<Value> = props
                    .iter()
                    .map(|(q, prop)| {
                        json!({ "name": q, "in": "query", "required": required.contains(&json!(q)), "schema": prop })
                    })
                    .collect();
                if let Some(list) = operation["parameters"].as_array_mut() {
                    list.extend(query);
                }
            }
        }
        let entry = paths
            .entry(format!("/v1/registry{path}"))
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    // The token server is no action: `docker login` and registries call it (decision 27).
    paths.insert(
        "/v1/registry/token".into(),
        json!({ "get": {
            "operationId": "registry.token",
            "tags": ["registry"],
            "summary": "A token for the built-in registry (the distribution token protocol).",
            "description": "Sign in with a personal API key as the Basic password (`docker login`) or as a Bearer credential. The token is RS256, valid 5 minutes, and names the asked repositories of the key's workspace: pull with `registry:read`, pull and push with `registry:push`; any other repository is left out.",
            "parameters": [
                { "name": "service", "in": "query", "required": true, "schema": { "type": "string" }, "description": "The registry the token is for (its `aud`)." },
                { "name": "scope", "in": "query", "required": false, "schema": { "type": "string" }, "description": "`repository:<name>:<actions>`, repeated or space-separated (at most 16)." }
            ],
            "responses": {
                "200": { "description": "`{token, access_token, expires_in, issued_at}`." },
                "400": { "description": "No `service`, or too many scopes." },
                "401": { "description": "No API key, or not a valid one (`WWW-Authenticate: Basic`)." },
                "503": { "description": "No token key is configured." }
            }
        } }),
    );
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "registry", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}

#[cfg(test)]
mod tests {
    use axum::http::header::AUTHORIZATION;
    use axum::http::{HeaderMap, HeaderValue};

    use super::basic_password;

    fn with(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn a_basic_credential_gives_its_password_and_nothing_else_does() {
        assert_eq!(
            basic_password(&with("Basic ZG9ja2VyOm9uZV9rZXk=")).as_deref(),
            Some("one_key")
        );
        assert_eq!(
            basic_password(&with("basic ZG9ja2VyOm9uZV9rZXk=")).as_deref(),
            Some("one_key"),
            "the scheme in any case"
        );
        for refused in [
            "Bearer one_key",
            "Basic ZG9ja2VyOg==",
            "Basic bm9jb2xvbg==",
            "Basic !!!",
            "Basic",
        ] {
            assert_eq!(basic_password(&with(refused)), None, "{refused}");
        }
        assert_eq!(basic_password(&HeaderMap::new()), None);
    }
}
