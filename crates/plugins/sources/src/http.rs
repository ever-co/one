//! The REST surface under `/v1/sources` (spec 029 / H08 §5). Each route is one action of
//! [`crate::actions`]: the route turns its path, query and body into the action's input and runs
//! it with the action's own permission and schema check, so REST, `/v1/actions`, MCP and the CLI
//! are one implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest as _, Multipart, Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};

use crate::Deps;

/// The router's state.
#[derive(Clone)]
pub(crate) struct Http {
    pub(crate) deps: Deps,
    pub(crate) actions: Arc<BTreeMap<&'static str, Arc<dyn Action>>>,
}

/// A refusal with the machine-readable reason the message starts with (`needs-reconnect`,
/// `connection-in-use`, `already-linked`, `link-refused`, …).
fn problem(e: OneError) -> ApiError {
    const REASONS: &[&str] = &[
        "needs-reconnect",
        "connection-in-use",
        "already-linked",
        "link-refused",
        "unknown-host",
        "unknown-kind",
        "unsupported-kind",
        "invalid-ref",
        "invalid-path",
        "invalid-commit",
        "unknown-commit",
        "network-refused",
        "not-a-git-repository",
        "hook-exists",
        "source-unavailable",
        "submodule-outside-connection",
        "host-key-changed",
        "invalid-host-key",
        "invalid-address",
        "too-large",
        "size-mismatch",
        "upload-missing",
        "upload-not-ready",
        "not-uploadable",
        "no-build-source",
    ];
    let reason = match &e {
        OneError::Conflict(d) | OneError::Invalid(d) | OneError::Forbidden(d) => d
            .split_once(':')
            .and_then(|(r, _)| REASONS.iter().find(|known| **known == r).copied()),
        _ => None,
    };
    let error = ApiError::from(e);
    match reason {
        Some(r) => error.with_reason(r),
        None => error,
    }
}

impl Http {
    /// The caller as an actor holding `permission` in their workspace.
    async fn actor(
        &self,
        principal: &ever_one_core::Principal,
        permission: &str,
    ) -> ApiResult<crate::ops::Actor> {
        let access =
            Access::require(&self.deps.pool, &self.deps.tenancy, principal, permission).await?;
        Ok(crate::ops::Actor {
            account: access.principal.account(),
            principal: access.principal,
            workspace: access.workspace,
        })
    }

    async fn run(
        &self,
        principal: &ever_one_core::Principal,
        name: &str,
        input: Value,
    ) -> ApiResult<Value> {
        let action = self
            .actions
            .get(name)
            .ok_or_else(|| ApiError::from(OneError::not_found(format!("action `{name}`"))))?;
        let access = Access::for_action(
            &self.deps.pool,
            &self.deps.tenancy,
            principal,
            action.as_ref(),
            &input,
        )
        .await?;
        ever_one_plugin_api::schema::validate(&action.input_schema(), &input)
            .map_err(|why| ApiError::invalid(format!("invalid-input: {why}")))?;
        ever_one_plugin_api::actions::on_object(
            access.scope.clone(),
            action.run(
                &ActionContext {
                    principal: access.principal,
                    workspace: access.workspace,
                },
                input,
            ),
        )
        .await
        .map_err(problem)
    }
}

/// A query string as an action's input: `page` and `limit` are integers, the rest strings.
fn query_input(query: BTreeMap<String, String>, extra: &[(&str, String)]) -> Value {
    let mut map = Map::new();
    for (k, v) in query {
        let value = match k.as_str() {
            "page" | "limit" => v.parse::<i64>().map_or(Value::String(v), Value::from),
            _ => Value::String(v),
        };
        map.insert(k, value);
    }
    for (k, v) in extra {
        map.insert((*k).to_owned(), Value::String(v.clone()));
    }
    Value::Object(map)
}

async fn list_connections(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.connections", json!({})).await.map(Json)
}

async fn connect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "sources.connect", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

/// The workspace's public connection of a host: `201` when made, `200` when it had one.
async fn connect_public(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "sources.connect_public", body).await?;
    let status = if out["reused"] == true {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(out)))
}

async fn disconnect(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.disconnect", json!({ "connection": id }))
        .await
        .map(Json)
}

async fn accept_host_key(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let mut input = body;
    let Some(map) = input.as_object_mut() else {
        return Err(ApiError::invalid("invalid-input: a JSON object"));
    };
    if map.contains_key("connection") {
        return Err(ApiError::invalid("`connection` is the path's"));
    }
    map.insert("connection".into(), Value::String(id));
    h.run(&p, "sources.accept_host_key", input).await.map(Json)
}

/// `POST /connections/{id}/authorize`: the host's page for the person to open (an empty body,
/// or `{ "redirect": … }`).
async fn authorize(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let mut input = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&body)
            .map_err(|e| ApiError::invalid(format!("invalid-input: {e}")))?
    };
    let Some(map) = input.as_object_mut() else {
        return Err(ApiError::invalid("invalid-input: a JSON object"));
    };
    if map.contains_key("connection") {
        return Err(ApiError::invalid("`connection` is the path's"));
    }
    map.insert("connection".into(), Value::String(id));
    h.run(&p, "sources.authorize", input).await.map(Json)
}

async fn apps_list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.apps", json!({})).await.map(Json)
}

async fn app_register(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h.run(&p, "sources.app_register", body).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn app_remove(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.app_remove", json!({ "app": id }))
        .await
        .map(Json)
}

#[derive(serde::Deserialize)]
struct AppCallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

/// `GET /apps/callback`: where the host sends the person back after they created the App; it
/// lands on the connections page either way.
async fn app_callback(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<AppCallbackQuery>,
) -> Response {
    let to = match crate::apps::callback(&h.deps, &p, q.code, q.state).await {
        Ok(to) => to,
        Err(message) => format!(
            "{}?error={}",
            crate::oauth::SETTINGS,
            url::form_urlencoded::byte_serialize(message.as_bytes()).collect::<String>()
        ),
    };
    (StatusCode::FOUND, [(LOCATION, to)]).into_response()
}

#[derive(serde::Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// `GET /oauth/callback`: where a host sends the person back after they authorized (or
/// declined) a connection's OAuth application; it lands on the connections page either way.
async fn oauth_callback(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let to = match crate::oauth::callback(&h.deps, &p, q.code, q.state, q.error).await {
        Ok(to) => to,
        Err(message) => format!(
            "{}?error={}",
            crate::oauth::SETTINGS,
            url::form_urlencoded::byte_serialize(message.as_bytes()).collect::<String>()
        ),
    };
    (StatusCode::FOUND, [(LOCATION, to)]).into_response()
}

async fn browse(
    h: &Http,
    p: &ever_one_core::Principal,
    action: &str,
    id: String,
    q: BTreeMap<String, String>,
) -> ApiResult<Json<Value>> {
    if q.contains_key("connection") {
        return Err(ApiError::invalid("`connection` is the path's"));
    }
    h.run(p, action, query_input(q, &[("connection", id)]))
        .await
        .map(Json)
}

async fn repos(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    browse(&h, &p, "sources.repos", id, q).await
}

async fn branches(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    browse(&h, &p, "sources.branches", id, q).await
}

async fn tags(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    browse(&h, &p, "sources.tags", id, q).await
}

async fn tree(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    browse(&h, &p, "sources.tree", id, q).await
}

async fn check(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.check", json!({ "resource": id }))
        .await
        .map(Json)
}

async fn hook_create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h
        .run(&p, "sources.hook_create", json!({ "resource": id }))
        .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn image_hook_create(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let out = h
        .run(&p, "sources.image_hook_create", json!({ "resource": id }))
        .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn hook_rotate(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.hook_rotate", json!({ "resource": id }))
        .await
        .map(Json)
}

/// For a local store, the sealed read lease is the only credential this handler accepts.
async fn checkout(
    State(h): State<Http>,
    headers: axum::http::HeaderMap,
) -> Result<Response, StatusCode> {
    use tokio::io::AsyncReadExt as _;

    let token = headers
        .get("x-one-upload")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    let (file, size) = crate::uploads::lease::fetch(&h.deps, token)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let chunks = futures_util::stream::try_unfold(file.take(size), |mut file| async move {
        let mut bytes = vec![0_u8; 64 * 1024];
        let n = file.read(&mut bytes).await?;
        bytes.truncate(n);
        Ok::<_, std::io::Error>((n != 0).then_some((bytes, file)))
    });
    Response::builder()
        .header(CONTENT_TYPE, "application/zstd")
        .header("content-length", size)
        .header("cache-control", "private, no-store")
        .header("x-content-type-options", "nosniff")
        .body(axum::body::Body::from_stream(chunks))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// `POST /resources/{resource}/uploads`: with JSON, `sources.upload` (where to send an archive
/// of a declared size); with the archive itself (`multipart/form-data`, its `archive` field or its
/// first file, or the raw bytes), the whole upload at once, up to 100 MiB.
async fn upload(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(resource): Path<String>,
    request: axum::extract::Request,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.starts_with("application/json") {
        let Json(mut body) = Json::<Value>::from_request(request, &())
            .await
            .map_err(|e| ApiError::invalid(format!("invalid-input: {}", e.body_text())))?;
        let Some(map) = body.as_object_mut() else {
            return Err(ApiError::invalid("invalid-input: a JSON object"));
        };
        if map.contains_key("resource") {
            return Err(ApiError::invalid("`resource` is the path's"));
        }
        map.insert("resource".into(), Value::String(resource));
        let out = h.run(&p, "sources.upload", body).await?;
        return Ok((StatusCode::CREATED, Json(out)));
    }
    let actor = h.actor(&p, "sources:write").await?;
    let started = crate::uploads::start_direct(&h.deps, &actor, &resource)
        .await
        .map_err(problem)?;
    let limit = crate::uploads::DIRECT_MAX;
    let view = if content_type.starts_with("multipart/form-data") {
        let mut form = Multipart::from_request(request, &())
            .await
            .map_err(|e| ApiError::invalid(format!("invalid-input: {}", e.body_text())))?;
        let mut received = None;
        while let Some(field) = form
            .next_field()
            .await
            .map_err(|e| ApiError::invalid(format!("invalid-input: {}", e.body_text())))?
        {
            if field.name() == Some("archive") || field.file_name().is_some() {
                let stream = field.map(|c| c.map_err(|e| e.body_text()));
                received = Some(
                    crate::uploads::receive(&h.deps, &actor, &started.id, stream, limit)
                        .await
                        .map_err(problem)?,
                );
                break;
            }
        }
        received.ok_or_else(|| ApiError::invalid("invalid-input: the form holds no archive"))?
    } else {
        let stream = request.into_body().into_data_stream();
        crate::uploads::receive(&h.deps, &actor, &started.id, stream, limit)
            .await
            .map_err(problem)?
    };
    Ok((StatusCode::ACCEPTED, Json(view)))
}

/// `PUT /uploads/{upload}/content`: a direct upload's bytes (the address `sources.upload` gave
/// when the store cannot presign); validation starts once they are in.
async fn upload_content(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(upload): Path<String>,
    body: axum::body::Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = h.actor(&p, "sources:write").await?;
    let view = crate::uploads::receive(
        &h.deps,
        &actor,
        &upload,
        body.into_data_stream(),
        crate::uploads::DIRECT_MAX,
    )
    .await
    .map_err(problem)?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

async fn upload_complete(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(upload): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.upload_complete", json!({ "upload": upload }))
        .await
        .map(Json)
}

async fn upload_get(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(upload): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.upload_get", json!({ "upload": upload }))
        .await
        .map(Json)
}

async fn uploads_list(
    State(h): State<Http>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(resource): Path<String>,
) -> ApiResult<Json<Value>> {
    h.run(&p, "sources.uploads", json!({ "resource": resource }))
        .await
        .map(Json)
}

/// The body limit of the routes that take an archive (a form's own framing included).
const UPLOAD_BODY_LIMIT: usize = 101 << 20;

const _: () = assert!(UPLOAD_BODY_LIMIT as u64 == crate::uploads::DIRECT_MAX + (1 << 20));

/// The routes, relative to `/v1/sources`, with the action each one runs (the `OpenAPI` fragment
/// and a test read this table).
pub(crate) const ROUTES: &[(&str, &str, &str)] = &[
    ("get", "/connections", "sources.connections"),
    ("post", "/connections", "sources.connect"),
    ("post", "/connections/public", "sources.connect_public"),
    ("delete", "/connections/{connection}", "sources.disconnect"),
    (
        "post",
        "/connections/{connection}/host-key",
        "sources.accept_host_key",
    ),
    (
        "post",
        "/connections/{connection}/authorize",
        "sources.authorize",
    ),
    ("get", "/apps", "sources.apps"),
    ("post", "/apps", "sources.app_register"),
    ("delete", "/apps/{app}", "sources.app_remove"),
    ("get", "/connections/{connection}/repos", "sources.repos"),
    (
        "get",
        "/connections/{connection}/branches",
        "sources.branches",
    ),
    ("get", "/connections/{connection}/tags", "sources.tags"),
    ("get", "/connections/{connection}/tree", "sources.tree"),
    ("get", "/resources/{resource}", "sources.check"),
    ("post", "/resources/{resource}/hooks", "sources.hook_create"),
    (
        "post",
        "/resources/{resource}/image-hook",
        "sources.image_hook_create",
    ),
    (
        "post",
        "/resources/{resource}/hooks/rotate",
        "sources.hook_rotate",
    ),
    ("get", "/resources/{resource}/uploads", "sources.uploads"),
    ("post", "/resources/{resource}/uploads", "sources.upload"),
    ("get", "/uploads/{upload}", "sources.upload_get"),
    (
        "post",
        "/uploads/{upload}/complete",
        "sources.upload_complete",
    ),
];

pub(crate) fn router(h: Http) -> Router {
    Router::new()
        .route("/connections", get(list_connections).post(connect))
        .route("/connections/public", post(connect_public))
        .route(
            "/connections/{connection}",
            axum::routing::delete(disconnect),
        )
        .route("/connections/{connection}/host-key", post(accept_host_key))
        .route("/connections/{connection}/authorize", post(authorize))
        .route("/oauth/callback", get(oauth_callback))
        .route("/apps", get(apps_list).post(app_register))
        .route("/apps/callback", get(app_callback))
        .route("/apps/{app}", axum::routing::delete(app_remove))
        .route("/connections/{connection}/repos", get(repos))
        .route("/connections/{connection}/branches", get(branches))
        .route("/connections/{connection}/tags", get(tags))
        .route("/connections/{connection}/tree", get(tree))
        .route("/resources/{resource}", get(check))
        .route(
            "/resources/{resource}/hooks",
            axum::routing::post(hook_create),
        )
        .route(
            "/resources/{resource}/image-hook",
            axum::routing::post(image_hook_create),
        )
        .route(
            "/resources/{resource}/hooks/rotate",
            axum::routing::post(hook_rotate),
        )
        // Only the route that takes an archive in a form raises the body limit (a raw body is
        // counted by the upload itself).
        .route(
            "/resources/{resource}/uploads",
            get(uploads_list)
                .post(upload)
                .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT)),
        )
        .route("/checkout", get(checkout))
        .route("/uploads/{upload}", get(upload_get))
        .route("/uploads/{upload}/complete", post(upload_complete))
        .route("/uploads/{upload}/content", put(upload_content))
        .with_state(h)
}

/// The local read is an HTTP-only capability. No user action issues a checkout URL.
fn checkout_route() -> Value {
    json!({ "get": {
        "operationId": "sources.checkout_upload",
        "tags": ["sources"],
        "summary": "Read one normalised archive using the builder's short-lived checkout lease.",
        "parameters": [{ "name": "x-one-upload", "in": "header", "required": true,
            "schema": { "type": "string" } }],
        "responses": {
            "200": { "description": "A verified upload.", "content": {
                "application/zstd": { "schema": { "type": "string", "format": "binary" } } } },
            "404": { "description": "Missing, expired or no longer available." }
        }
    }})
}

/// The `OpenAPI` fragment: one operation per route, its request body or query the action's
/// input schema.
pub(crate) fn openapi(actions: &[Arc<dyn Action>]) -> Option<utoipa::openapi::OpenApi> {
    let mut paths = Map::new();
    for (method, path, name) in ROUTES {
        let Some(action) = actions.iter().find(|a| a.name() == *name) else {
            continue;
        };
        let full = format!("/v1/sources{path}");
        let schema = action.input_schema();
        let mut params = Vec::new();
        for id in ["connection", "resource", "upload", "app"] {
            if path.contains(&format!("{{{id}}}")) {
                params.push(json!({ "name": id, "in": "path", "required": true,
                                     "schema": { "type": "string" } }));
            }
        }
        if *method == "get"
            && let Some(props) = schema.get("properties").and_then(Value::as_object)
        {
            let required: Vec<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            for (name, prop) in props {
                if path.contains(&format!("{{{name}}}")) {
                    continue;
                }
                params.push(json!({ "name": name, "in": "query",
                                     "required": required.contains(&name.as_str()),
                                     "schema": prop }));
            }
        }
        let mut operation = json!({
            "operationId": name,
            "tags": ["sources"],
            "summary": action.description(),
            "description": format!("Action `{name}`; needs `{}`.", action.permission()),
            "parameters": params,
            "responses": {
                "200": { "description": "Done." },
                "400": { "description": "Invalid input (problem+json)." },
                "403": { "description": "Missing permission, or the host refused the link." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "Conflicts with the current state (problem+json with a reason: needs-reconnect, connection-in-use, already-linked)." }
            }
        });
        if *name == "sources.upload" {
            // JSON starts an upload of a declared size; the archive itself does it all at once.
            operation["requestBody"] = json!({
                "required": true,
                "content": {
                    "application/json": { "schema": schema },
                    "multipart/form-data": { "schema": { "type": "object",
                        "properties": { "archive": { "type": "string", "format": "binary" } } } },
                    "application/octet-stream": { "schema": { "type": "string", "format": "binary" } }
                }
            });
        } else if *method == "post" && !path.contains("/hooks") && !path.ends_with("/complete") {
            operation["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": schema } }
            });
        }
        let entry = paths
            .entry(full)
            .or_insert_with(|| Value::Object(Map::new()));
        entry[*method] = operation;
    }
    paths.insert("/v1/sources/checkout".into(), checkout_route());
    // A direct upload's bytes: REST only (no action carries an archive).
    paths.insert(
        "/v1/sources/uploads/{upload}/content".into(),
        json!({ "put": {
            "operationId": "sources.upload_content",
            "tags": ["sources"],
            "summary": "Send a direct upload's archive (at most 100 MiB); validation starts once it is in.",
            "description": "The address `sources.upload` answers when the object store cannot presign; needs `sources:write`.",
            "parameters": [{ "name": "upload", "in": "path", "required": true, "schema": { "type": "string" } }],
            "requestBody": { "required": true, "content": {
                "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } } },
            "responses": {
                "202": { "description": "Received; validating." },
                "400": { "description": "Too large, empty, or not the declared size (problem+json)." },
                "404": { "description": "Not found, or not in your workspace." },
                "409": { "description": "The upload is not receiving (problem+json, reason not-uploadable)." }
            }
        } }),
    );
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "sources", "version": crate::MANIFEST.version },
        "paths": paths
    });
    serde_json::from_value(doc).ok()
}
