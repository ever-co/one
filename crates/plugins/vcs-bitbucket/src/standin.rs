//! A stand-in for Bitbucket Cloud's REST API 2.0 (tests only; feature `standin` lets the
//! server's end-to-end suite start one): the routes the provider calls, in front of the
//! conformance kit's in-memory host, with Bitbucket's shapes (UUIDs, `values` pages with a
//! `next` address, `target.hash`, short pull-request hashes). Only an admin manages webhooks,
//! and every hook keeps the body it was created with, so a test can assert the secret and the
//! events. A workspace access token lists nothing as a member, only through its workspaces.
//!
//! Tests never call the real Bitbucket.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_vcs_api::conformance::model::{MemComment, MemRepo, MemStatus, MemoryHost};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

/// An access token of a repository admin (manages webhooks).
pub const ADMIN: &str = "bbt-admin";
/// An access token that reads everything and manages nothing.
pub const READER: &str = "bbt-reader";
/// A workspace access token: no member listing, its workspaces instead.
pub const WORKSPACE: &str = "bbt-workspace";
/// The user of an app password (`basic`), with admin rights.
pub const APP_USER: &str = "ada";
/// That user's app password.
pub const APP_PASSWORD: &str = "app-password-1";

/// A repository webhook as it was created.
#[derive(Debug, Clone)]
pub struct StandinHook {
    /// The host's id (a UUID in braces).
    pub uuid: String,
    /// The repository.
    pub repository: u64,
    /// The body it was created (or last updated) with.
    pub body: Value,
}

/// A repository access key (deploy key) as it was added.
#[derive(Debug, Clone)]
pub struct StandinKey {
    /// The host's id.
    pub id: i64,
    /// The repository.
    pub repository: u64,
    /// The body it was added with (`key`, `label`).
    pub body: Value,
}

/// The stand-in's state.
#[derive(Clone, Default)]
pub struct Standin {
    /// The repositories.
    pub host: MemoryHost,
    hooks: Arc<Mutex<Vec<StandinHook>>>,
    keys: Arc<Mutex<Vec<StandinKey>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    Admin,
    Reader,
    Workspace,
    Anonymous,
}

fn status(code: StatusCode, message: &str) -> Response {
    (
        code,
        Json(json!({ "type": "error", "error": { "message": message } })),
    )
        .into_response()
}

fn not_found() -> Response {
    status(StatusCode::NOT_FOUND, "not found")
}

fn caller(headers: &HeaderMap) -> Result<Caller, Response> {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return Ok(Caller::Anonymous);
    };
    if let Some(token) = value.strip_prefix("Bearer ") {
        return match token {
            ADMIN => Ok(Caller::Admin),
            READER => Ok(Caller::Reader),
            WORKSPACE => Ok(Caller::Workspace),
            _ => Err(status(StatusCode::UNAUTHORIZED, "invalid token")),
        };
    }
    let pair = value
        .strip_prefix("Basic ")
        .and_then(|b| STANDARD.decode(b).ok())
        .and_then(|b| String::from_utf8(b).ok());
    if pair.as_deref() == Some(format!("{APP_USER}:{APP_PASSWORD}").as_str()) {
        Ok(Caller::Admin)
    } else {
        Err(status(StatusCode::UNAUTHORIZED, "invalid credentials"))
    }
}

/// A repository's stable id, as Bitbucket spells one.
#[must_use]
pub fn uuid_of(id: u64) -> String {
    format!("{{00000000-0000-4000-8000-{id:012x}}}")
}

fn repo_json(r: &MemRepo) -> Value {
    json!({
        "type": "repository",
        "uuid": uuid_of(r.id),
        "name": r.name,
        "slug": r.name,
        "full_name": r.full_name(),
        "is_private": r.private,
        "mainbranch": { "type": "branch", "name": r.default_branch },
        "workspace": { "slug": r.owner },
        "links": {
            "html": { "href": format!("https://bitbucket.example/{}", r.full_name()) },
            "clone": [
                { "name": "https", "href": format!("https://bitbucket.example/{}.git", r.full_name()) },
                { "name": "ssh", "href": format!("git@bitbucket.org:{}.git", r.full_name()) },
            ],
        },
    })
}

/// One page of `items` as Bitbucket answers a listing, with a `next` address under `url`.
fn page_of(items: Vec<Value>, query: &BTreeMap<String, String>, url: &str) -> Response {
    let page: usize = query
        .get("page")
        .and_then(|p| p.parse().ok())
        .unwrap_or(1)
        .max(1);
    let len: usize = query
        .get("pagelen")
        .and_then(|p| p.parse().ok())
        .unwrap_or(10)
        .clamp(1, 1000);
    let total = items.len();
    let values: Vec<Value> = items.into_iter().skip((page - 1) * len).take(len).collect();
    let mut out = json!({ "page": page, "pagelen": len, "size": total, "values": values });
    if page * len < total {
        let mut next: Vec<(String, String)> = query
            .iter()
            .filter(|(k, _)| k.as_str() != "page")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        next.push(("page".into(), (page + 1).to_string()));
        let q: Vec<String> = next
            .iter()
            .map(|(k, v)| format!("{k}={}", v.replace(' ', "%20").replace('"', "%22")))
            .collect();
        out["next"] = Value::String(format!("{url}?{}", q.join("&")));
    }
    Json(out).into_response()
}

/// This request's own address (scheme, host and path), for `next`.
fn here(headers: &HeaderMap, path: &str) -> String {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("127.0.0.1");
    format!("http://{host}{path}")
}

impl Standin {
    /// Every access key that exists now.
    #[must_use]
    pub fn keys(&self) -> Vec<StandinKey> {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Every hook that exists now.
    #[must_use]
    pub fn hooks(&self) -> Vec<StandinHook> {
        self.hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn readable(&self, who: Caller, owner: &str, name: &str) -> Result<MemRepo, Response> {
        let repo = self.host.repo(owner, name).ok_or_else(not_found)?;
        if repo.private && who == Caller::Anonymous {
            return Err(not_found());
        }
        Ok(repo)
    }

    fn listed(&self, who: Caller, workspace: Option<&str>, q: Option<&String>) -> Vec<Value> {
        // `q=name ~ "x"`: the quoted part, case-insensitively.
        let wanted = q.and_then(|q| q.split('"').nth(1)).map(str::to_lowercase);
        self.host
            .repos()
            .iter()
            .filter(|r| who != Caller::Anonymous || !r.private)
            .filter(|r| workspace.is_none_or(|w| r.owner == w))
            .filter(|r| {
                wanted
                    .as_ref()
                    .is_none_or(|w| r.name.to_lowercase().contains(w))
            })
            .map(repo_json)
            .collect()
    }
}

async fn user(headers: HeaderMap) -> Response {
    match caller(&headers) {
        Ok(Caller::Admin) => {
            Json(json!({ "username": "bb-admin", "nickname": "bb-admin" })).into_response()
        }
        Ok(Caller::Reader) => {
            Json(json!({ "username": "bb-reader", "nickname": "bb-reader" })).into_response()
        }
        // An access token acts as a bot user without a username.
        Ok(Caller::Workspace) => Json(json!({ "nickname": "acme-bot" })).into_response(),
        Ok(Caller::Anonymous) => status(StatusCode::UNAUTHORIZED, "authentication required"),
        Err(refused) => refused,
    }
}

async fn repositories(
    State(s): State<Standin>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let mut items = s.listed(who, None, query.get("q"));
    if query.contains_key("role") && who == Caller::Workspace {
        items.clear();
    }
    page_of(items, &query, &here(&headers, "/2.0/repositories"))
}

async fn workspaces(
    State(s): State<Standin>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = caller(&headers) {
        return refused;
    }
    let mut slugs: Vec<String> = s.host.repos().iter().map(|r| r.owner.clone()).collect();
    slugs.sort();
    slugs.dedup();
    let items = slugs
        .into_iter()
        .map(|slug| json!({ "slug": slug }))
        .collect();
    page_of(items, &query, &here(&headers, "/2.0/workspaces"))
}

async fn workspace_repos(
    State(s): State<Standin>,
    Path(workspace): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let items = s.listed(who, Some(&workspace), query.get("q"));
    page_of(
        items,
        &query,
        &here(&headers, &format!("/2.0/repositories/{workspace}")),
    )
}

async fn repo(
    State(s): State<Standin>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    match s.readable(who, &owner, &name) {
        Ok(r) => Json(repo_json(&r)).into_response(),
        Err(refused) => refused,
    }
}

fn commit_json(r: &MemRepo, sha: &str) -> Option<Value> {
    // A short hash names the commit it starts.
    let full = r
        .commits
        .iter()
        .find(|c| c.sha == sha || (sha.len() >= 7 && c.sha.starts_with(sha)))?
        .sha
        .clone();
    let c = r.commit(&full)?;
    Some(json!({
        "type": "commit",
        "hash": c.sha,
        "message": c.message,
        "date": c.at.format(&Rfc3339).unwrap_or_default(),
        "author": { "raw": format!("{} <{}@example.com>", c.author, c.author.to_lowercase()),
                    "user": { "display_name": c.author } },
        "links": { "html": { "href": format!("https://bitbucket.example/{}/commits/{}", r.full_name(), c.sha) } },
    }))
}

fn pull_json(s: &Standin, r: &MemRepo, number: &str) -> Option<Value> {
    let p = r.pulls.get(&number.parse().ok()?)?;
    let head_uuid = if p.head_repo.eq_ignore_ascii_case(&r.full_name()) {
        Some(uuid_of(r.id))
    } else {
        p.head_repo
            .split_once('/')
            .and_then(|(o, n)| s.host.repo(o, n))
            .map(|fork| uuid_of(fork.id))
    };
    let state = match p.state.as_str() {
        "open" => "OPEN",
        "merged" => "MERGED",
        _ => "DECLINED",
    };
    Some(json!({
        "id": p.number,
        "title": p.title,
        "state": state,
        "draft": p.draft,
        "author": { "nickname": p.author },
        "source": {
            "branch": { "name": p.head_ref },
            // Bitbucket names the head by its first 12 characters.
            "commit": { "hash": p.head_sha.chars().take(12).collect::<String>() },
            "repository": head_uuid.map(|u| json!({ "uuid": u, "full_name": p.head_repo })),
        },
        "destination": {
            "branch": { "name": p.base_ref },
            "repository": { "uuid": uuid_of(r.id), "full_name": r.full_name() },
        },
    }))
}

/// A repository's access keys: added and removed by its admins.
fn keys(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    id: Option<&str>,
    body: &Value,
) -> Response {
    if who != Caller::Admin {
        return status(StatusCode::FORBIDDEN, "must be a repository admin");
    }
    let mut keys = s.keys.lock().unwrap_or_else(PoisonError::into_inner);
    match (method.as_str(), id.and_then(|id| id.parse::<i64>().ok())) {
        ("POST", None) => {
            if body["key"].as_str().is_none_or(str::is_empty) {
                return status(StatusCode::BAD_REQUEST, "key is required");
            }
            let id = keys.iter().map(|k| k.id).max().unwrap_or(0) + 1;
            keys.push(StandinKey {
                id,
                repository: r.id,
                body: body.clone(),
            });
            Json(json!({ "id": id, "key": body["key"], "label": body["label"] })).into_response()
        }
        ("DELETE", Some(id)) => {
            let before = keys.len();
            keys.retain(|k| !(k.id == id && k.repository == r.id));
            if keys.len() == before {
                not_found()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        _ => not_found(),
    }
}

fn hooks(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    id: Option<&str>,
    body: &Value,
) -> Response {
    if who != Caller::Admin {
        return status(
            StatusCode::FORBIDDEN,
            "the credential lacks the webhook permission",
        );
    }
    let mut hooks = s.hooks.lock().unwrap_or_else(PoisonError::into_inner);
    match (method.as_str(), id) {
        ("GET", None) => Json(json!({ "values": hooks
            .iter()
            .filter(|h| h.repository == r.id)
            .map(|h| json!({ "uuid": h.uuid, "url": h.body["url"], "active": true }))
            .collect::<Vec<_>>() }))
        .into_response(),
        ("POST", None) => {
            let uuid = format!("{{11111111-0000-4000-8000-{:012x}}}", hooks.len() + 1);
            hooks.push(StandinHook {
                uuid: uuid.clone(),
                repository: r.id,
                body: body.clone(),
            });
            (StatusCode::CREATED, Json(json!({ "uuid": uuid }))).into_response()
        }
        ("PUT", Some(id)) => match hooks
            .iter_mut()
            .find(|h| h.uuid == id && h.repository == r.id)
        {
            Some(hook) => {
                hook.body = body.clone();
                Json(json!({ "uuid": id })).into_response()
            }
            None => not_found(),
        },
        ("DELETE", Some(id)) => {
            let before = hooks.len();
            hooks.retain(|h| !(h.uuid == id && h.repository == r.id));
            if hooks.len() == before {
                not_found()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        _ => not_found(),
    }
}

/// `src/{commit}/{path}`: a file's bytes (or its metadata with `format=meta`), or a folder's
/// entries, recursively to `max_depth`.
fn src(r: &MemRepo, rest: &str, query: &BTreeMap<String, String>, url: &str) -> Response {
    let (sha, path) = rest.split_once('/').unwrap_or((rest, ""));
    let Some(sha) = r.resolve(sha) else {
        return not_found();
    };
    let Some(tree) = r.tree(&sha) else {
        return not_found();
    };
    let path = path.trim_matches('/');
    let meta = query.get("format").map(String::as_str) == Some("meta");
    if !path.is_empty()
        && let Some(content) = r.blob(&sha, path)
    {
        return if meta {
            Json(json!({ "type": "commit_file", "path": path, "size": content.len() }))
                .into_response()
        } else {
            content.to_owned().into_response()
        };
    }
    let is_dir = path.is_empty() || tree.iter().any(|e| e.dir && e.path == path);
    if !is_dir {
        return not_found();
    }
    if meta {
        return Json(json!({ "type": "commit_directory", "path": path })).into_response();
    }
    let depth: usize = query
        .get("max_depth")
        .and_then(|d| d.parse().ok())
        .unwrap_or(1)
        .max(1);
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let items: Vec<Value> = tree
        .iter()
        .filter(|e| e.path.starts_with(&prefix) && e.path != path)
        .filter(|e| e.path[prefix.len()..].split('/').count() <= depth)
        .map(|e| {
            if e.dir {
                json!({ "type": "commit_directory", "path": e.path })
            } else {
                json!({ "type": "commit_file", "path": e.path, "size": e.size, "attributes": [] })
            }
        })
        .collect();
    page_of(items, query, url)
}

/// The account a caller writes as.
fn login_of(who: Caller) -> &'static str {
    match who {
        Caller::Admin => "bb-admin",
        Caller::Reader => "bb-reader",
        Caller::Workspace => "acme-bot",
        Caller::Anonymous => "anonymous",
    }
}

fn comment_json(c: &MemComment) -> Value {
    json!({
        "type": "pullrequest_comment",
        "id": c.id,
        "deleted": false,
        "content": { "raw": c.body },
        "user": { "nickname": c.author },
    })
}

/// The refusal for a caller who may not write, `None` for one who may.
fn writer(who: Caller) -> Option<Response> {
    match who {
        Caller::Admin | Caller::Workspace => None,
        Caller::Reader => Some(status(StatusCode::FORBIDDEN, "no write access")),
        Caller::Anonymous => Some(status(StatusCode::UNAUTHORIZED, "authentication required")),
    }
}

/// `commit/{sha}/statuses/build`: a build status, written by anyone who can write.
fn build_status(s: &Standin, who: Caller, r: &MemRepo, sha: &str, body: &Value) -> Response {
    if let Some(refused) = writer(who) {
        return refused;
    }
    let Some(full) = r.resolve(sha) else {
        return not_found();
    };
    let (Some(key), Some(state)) = (body["key"].as_str(), body["state"].as_str()) else {
        return status(StatusCode::BAD_REQUEST, "key and state are required");
    };
    let Some(url) = body["url"].as_str().filter(|u| !u.is_empty()) else {
        return status(StatusCode::BAD_REQUEST, "url is required");
    };
    let state = match state {
        "INPROGRESS" => "pending",
        "SUCCESSFUL" => "success",
        "FAILED" => "failure",
        "STOPPED" => "error",
        _ => return status(StatusCode::BAD_REQUEST, "unknown state"),
    };
    let written = s.host.set_status(
        &r.owner,
        &r.name,
        MemStatus {
            sha: full,
            context: key.to_owned(),
            state: state.to_owned(),
            target_url: Some(url.to_owned()),
            description: body["description"].as_str().unwrap_or_default().to_owned(),
        },
    );
    if !written {
        return not_found();
    }
    (
        StatusCode::CREATED,
        Json(json!({ "type": "build", "key": key, "url": url })),
    )
        .into_response()
}

/// `pullrequests/{number}/comments[/{id}]`.
#[allow(clippy::too_many_arguments, reason = "one request's parts")]
fn pr_comments(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    number: &str,
    id: Option<&str>,
    method: &Method,
    body: &Value,
    query: &BTreeMap<String, String>,
    url: &str,
) -> Response {
    let Some(number) = number
        .parse::<u64>()
        .ok()
        .filter(|n| r.pulls.contains_key(n))
    else {
        return not_found();
    };
    let raw = body["content"]["raw"].as_str().unwrap_or_default();
    let all = s.host.comments(&r.owner, &r.name, number);
    match (method.as_str(), id) {
        ("GET", None) => page_of(all.iter().map(comment_json).collect(), query, url),
        ("POST", None) => {
            if let Some(refused) = writer(who) {
                return refused;
            }
            let Some(id) = s
                .host
                .add_comment(&r.owner, &r.name, number, login_of(who), raw)
            else {
                return not_found();
            };
            let made = s.host.comments(&r.owner, &r.name, number);
            match made.iter().find(|c| c.id == id) {
                Some(c) => (StatusCode::CREATED, Json(comment_json(c))).into_response(),
                None => not_found(),
            }
        }
        ("PUT", Some(id)) => {
            if let Some(refused) = writer(who) {
                return refused;
            }
            let Some(id) = id
                .parse::<u64>()
                .ok()
                .filter(|id| all.iter().any(|c| c.id == *id))
            else {
                return not_found();
            };
            match s.host.edit_comment(&r.owner, &r.name, id, raw) {
                Some(c) => Json(comment_json(&c)).into_response(),
                None => not_found(),
            }
        }
        _ => not_found(),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one arm per route under a repository; splitting them would hide the table"
)]
async fn repo_rest(
    State(s): State<Standin>,
    method: Method,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let r = match s.readable(who, &owner, &name) {
        Ok(r) => r,
        Err(refused) => return refused,
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let url = here(
        &headers,
        &format!("/2.0/repositories/{owner}/{name}/{rest}"),
    );
    let after = |prefix: &str| -> Option<Option<&str>> {
        if rest == prefix {
            Some(None)
        } else {
            rest.strip_prefix(prefix)
                .and_then(|r| r.strip_prefix('/'))
                .map(Some)
        }
    };
    let target = |name: &str, sha: &str| json!({ "name": name, "target": { "type": "commit", "hash": sha } });
    if let Some(name) = after("refs/branches") {
        return match name {
            None => page_of(
                r.branches.iter().map(|(n, sha)| target(n, sha)).collect(),
                &query,
                &url,
            ),
            Some(name) => match r.branches.get(name) {
                Some(sha) => Json(target(name, sha)).into_response(),
                None => not_found(),
            },
        };
    }
    if let Some(name) = after("refs/tags") {
        return match name {
            // Newest first.
            None => page_of(
                r.tags.iter().rev().map(|(n, sha)| target(n, sha)).collect(),
                &query,
                &url,
            ),
            Some(name) => match r.tags.iter().rev().find(|(t, _)| t == name) {
                Some((t, sha)) => Json(target(t, sha)).into_response(),
                None => not_found(),
            },
        };
    }
    if let Some(Some(rest)) = after("commit")
        && let Some(sha) = rest.strip_suffix("/statuses/build")
    {
        return if method == Method::POST {
            build_status(&s, who, &r, sha, &body)
        } else {
            not_found()
        };
    }
    if let Some(Some(sha)) = after("commit") {
        return match commit_json(&r, sha) {
            Some(v) => Json(v).into_response(),
            None => not_found(),
        };
    }
    if let Some(Some(rest)) = after("src") {
        return src(&r, rest, &query, &url);
    }
    if let Some(Some(spec)) = after("diffstat") {
        let Some((head, base)) = spec.split_once("..") else {
            return not_found();
        };
        let Some(diff) = r.compare(base, head) else {
            return not_found();
        };
        let mut items = Vec::new();
        for p in &diff.added {
            items.push(json!({ "status": "added", "old": null, "new": { "path": p } }));
        }
        for p in &diff.modified {
            items.push(json!({ "status": "modified", "old": { "path": p }, "new": { "path": p } }));
        }
        for p in &diff.removed {
            items.push(json!({ "status": "removed", "old": { "path": p }, "new": null }));
        }
        return page_of(items, &query, &url);
    }
    if let Some(Some(rest)) = after("pullrequests") {
        let mut parts = rest.splitn(3, '/');
        if let (Some(number), Some("comments")) = (parts.next(), parts.next()) {
            return pr_comments(
                &s,
                who,
                &r,
                number,
                parts.next(),
                &method,
                &body,
                &query,
                &url,
            );
        }
    }
    if let Some(Some(number)) = after("pullrequests") {
        return match pull_json(&s, &r, number) {
            Some(v) => Json(v).into_response(),
            None => not_found(),
        };
    }
    if let Some(id) = after("hooks") {
        return hooks(&s, who, &r, &method, id, &body);
    }
    if let Some(id) = after("deploy-keys") {
        return keys(&s, who, &r, &method, id, &body);
    }
    not_found()
}

/// The stand-in's routes (under `/2.0`, as the provider calls them).
pub fn router(s: Standin) -> Router {
    Router::new()
        .route("/2.0/user", get(user))
        .route("/2.0/workspaces", get(workspaces))
        .route("/2.0/repositories", get(repositories))
        .route("/2.0/repositories/{workspace}", get(workspace_repos))
        .route("/2.0/repositories/{workspace}/{repo}", get(repo))
        .route(
            "/2.0/repositories/{workspace}/{repo}/{*rest}",
            any(repo_rest),
        )
        .with_state(s)
}

/// Starts a stand-in on a loopback port; its base URL (the API is under `/2.0`) and state.
///
/// # Errors
/// When no loopback port can be bound.
pub async fn serve() -> std::io::Result<(String, Standin)> {
    let standin = Standin::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let app = router(standin.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((base, standin))
}

#[cfg(test)]
mod host {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use ever_one_http_api::PublicUrl;
    use ever_one_vcs_api::conformance::ScriptedHost;
    use ever_one_vcs_api::{Credential, RepoRef, SourceCx, VcsProvider};

    use super::{ADMIN, Standin};

    /// The real provider in front of a running stand-in: a `vcs-conformance` host.
    pub(crate) struct BitbucketHost {
        pub(crate) standin: Standin,
        pub(crate) bitbucket: crate::Bitbucket,
        pub(crate) base: String,
        credential: Credential,
        workspace: WorkspaceId,
    }

    pub(crate) fn token(value: &str) -> Credential {
        Credential::Token {
            value: value.into(),
            refresh: None,
            expires_at: None,
            user: None,
        }
    }

    impl BitbucketHost {
        pub(crate) async fn start() -> Self {
            let (base, standin) = super::serve().await.expect("a loopback port");
            Self {
                bitbucket: crate::Bitbucket::new(
                    &format!("{base}/2.0"),
                    &base,
                    PublicUrl("https://one.example".into()),
                )
                .expect("a client"),
                standin,
                base,
                credential: token(ADMIN),
                workspace: WorkspaceId::new(),
            }
        }

        pub(crate) fn with(mut self, credential: Credential) -> Self {
            self.credential = credential;
            self
        }
    }

    #[async_trait]
    impl ScriptedHost for BitbucketHost {
        fn provider(&self) -> Arc<dyn VcsProvider> {
            Arc::new(self.bitbucket.clone())
        }

        fn cx(&self) -> SourceCx {
            SourceCx::new(self.workspace, "con_standin", self.credential.clone())
        }

        async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
            let repo = self.standin.host.create("acme", name, files);
            Ok(RepoRef {
                host: "bitbucket".into(),
                owner: repo.owner,
                repo: repo.name,
            })
        }

        async fn commit(
            &self,
            repo: &RepoRef,
            branch: &str,
            changes: &[(&str, Option<&str>)],
            message: &str,
        ) -> Result<String, String> {
            self.standin
                .host
                .commit(&repo.owner, &repo.repo, branch, changes, message)
                .ok_or_else(|| "no such repository".to_owned())
        }

        async fn tag(&self, repo: &RepoRef, name: &str, sha: &str) -> Result<(), String> {
            if self.standin.host.tag(&repo.owner, &repo.repo, name, sha) {
                Ok(())
            } else {
                Err("no such commit".to_owned())
            }
        }

        async fn open_pull(&self, repo: &RepoRef, head: &str) -> Result<u64, String> {
            self.standin
                .host
                .open_pull(&repo.owner, &repo.repo, head, "main", "mallory")
                .ok_or_else(|| "no such branch".to_owned())
        }

        async fn statuses(
            &self,
            repo: &RepoRef,
            sha: &str,
        ) -> Result<Vec<(String, String, Option<String>)>, String> {
            Ok(self
                .standin
                .host
                .statuses(&repo.owner, &repo.repo, sha)
                .into_iter()
                .map(|s| (s.context, s.state, s.target_url))
                .collect())
        }

        async fn comments(&self, repo: &RepoRef, number: u64) -> Result<Vec<String>, String> {
            Ok(self
                .standin
                .host
                .comments(&repo.owner, &repo.repo, number)
                .into_iter()
                .map(|c| c.body)
                .collect())
        }
    }
}

// A-H08-2: the kit against the stand-in.
#[cfg(test)]
ever_one_vcs_api::vcs_conformance!(async { Some(host::BitbucketHost::start().await) });

#[cfg(test)]
ever_one_vcs_api::vcs_conformance_feedback!(async { Some(host::BitbucketHost::start().await) });

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use ever_one_core::{AccountId, OneError};
    use ever_one_vcs_api::conformance::ScriptedHost as _;
    use ever_one_vcs_api::conformance::model::MemPull;
    use ever_one_vcs_api::{
        CloneAuth, Credential, HookEvent, HookSpec, RepoPermission, SourceCx, VcsProvider as _,
    };

    use super::host::{BitbucketHost, token};
    use super::{APP_PASSWORD, APP_USER, READER, WORKSPACE};

    /// Decision 13: an access key added by an admin (read-only, as Bitbucket's are); the
    /// repository's clones then go over SSH to bitbucket.org with bitbucket.org's published keys
    /// as `known_hosts`; a checkout with private submodules keeps the connection's credential;
    /// the key is removed again.
    #[tokio::test]
    async fn deploy_keys_clone_over_ssh_to_bitbucket_org() {
        let host = BitbucketHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let public =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIVIC02vnjFyL+I4RHfvIGNtOgJMe769VTF1VR4EB3ZB";
        assert!(
            host.bitbucket
                .add_deploy_key(&host.cx(), &shop, public, false)
                .await
                .is_err(),
            "Bitbucket's keys only read"
        );
        let reader = BitbucketHost::start().await.with(token(READER));
        let api = reader.create_repo("api", &[("a.txt", "a")]).await.unwrap();
        let refused = reader
            .bitbucket
            .add_deploy_key(&reader.cx(), &api, public, true)
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");

        let added = host
            .bitbucket
            .add_deploy_key(&host.cx(), &shop, public, true)
            .await
            .unwrap();
        let keys = host.standin.keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].body["key"], public);

        let mut cx = host.cx();
        cx.repo_credential = Some(Credential::SshKey {
            private: "-----BEGIN OPENSSH PRIVATE KEY----- test".into(),
            public: public.into(),
        });
        let lease = host
            .bitbucket
            .clone_credential(&cx, &shop, time::Duration::minutes(10))
            .await
            .unwrap();
        assert_eq!(lease.url, "git@bitbucket.org:acme/shop.git");
        assert!(lease.narrowed);
        let CloneAuth::SshKey { known_hosts, .. } = &lease.auth else {
            panic!("an SSH lease: {lease:?}");
        };
        let known = known_hosts.as_deref().unwrap();
        assert!(
            known.lines().all(|l| l.starts_with("bitbucket.org ")) && known.lines().count() == 2,
            "{known}"
        );
        let with_submodules = host
            .bitbucket
            .clone_credential_with(
                &cx,
                &shop,
                std::slice::from_ref(&shop),
                time::Duration::minutes(10),
            )
            .await
            .unwrap();
        assert!(matches!(with_submodules.auth, CloneAuth::Header { .. }));

        host.bitbucket
            .remove_deploy_key(&cx, &shop, &added)
            .await
            .unwrap();
        assert!(host.standin.keys().is_empty());
    }

    /// Decision 9: the webhook is created once with One's own secret and the push and
    /// pull-request events, and updated in place; a credential without the webhook permission
    /// is refused.
    #[tokio::test]
    async fn hooks_are_installed_once_with_our_secret() {
        let host = BitbucketHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let spec = |secret: &str| HookSpec {
            id: "hk_01J9W6ZZZZZZZZZZZZZZZZZZZZ".into(),
            secret: secret.into(),
            events: vec![HookEvent::Push, HookEvent::Tag, HookEvent::PullRequest],
        };
        let installed = host
            .bitbucket
            .install_webhook(&host.cx(), &shop, &spec("s3cret-one"))
            .await
            .unwrap();
        assert_eq!(
            installed.url,
            "https://one.example/v1/hooks/bitbucket/hk_01J9W6ZZZZZZZZZZZZZZZZZZZZ"
        );
        assert!(installed.external_id.starts_with('{'), "{installed:?}");
        let hooks = host.standin.hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].body["secret"], "s3cret-one");
        let events: Vec<&str> = hooks[0].body["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str())
            .collect();
        assert!(events.contains(&"repo:push") && events.contains(&"pullrequest:fulfilled"));
        let again = host
            .bitbucket
            .install_webhook(&host.cx(), &shop, &spec("s3cret-two"))
            .await
            .unwrap();
        assert_eq!(again.external_id, installed.external_id);
        let hooks = host.standin.hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].body["secret"], "s3cret-two");

        let reader = BitbucketHost::start().await.with(token(READER));
        let repo = reader.create_repo("api", &[("a.txt", "a")]).await.unwrap();
        let refused = reader
            .bitbucket
            .install_webhook(&reader.cx(), &repo, &spec("x"))
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");

        host.bitbucket
            .remove_webhook(&host.cx(), &shop, &installed)
            .await
            .unwrap();
        assert!(host.standin.hooks().is_empty());
        host.bitbucket
            .remove_webhook(&host.cx(), &shop, &installed)
            .await
            .unwrap();
    }

    /// Decisions 9 and 22: a pull request's short head hash is resolved to the full commit,
    /// `from_fork` is right, the author's permission is `unknown`, and clones use the
    /// connection's credential (`x-token-auth` for a token) and say it is not narrowed.
    #[tokio::test]
    async fn pull_requests_permissions_and_clones_use_the_connection() {
        let host = BitbucketHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let head = host
            .commit(&shop, "feature/cart", &[("c.txt", Some("c"))], "cart")
            .await
            .unwrap();
        let pull = |number, head_repo: &str, state: &str| MemPull {
            number,
            title: "Cart".into(),
            state: state.into(),
            head_sha: head.clone(),
            head_ref: "feature/cart".into(),
            head_repo: head_repo.into(),
            base_ref: "main".into(),
            author: "mallory".into(),
            draft: false,
            labels: Vec::new(),
        };
        host.standin.host.update("acme", "shop", |r| {
            r.pulls.insert(7, pull(7, "acme/shop", "open"));
            r.pulls.insert(8, pull(8, "mallory/shop", "merged"));
        });
        let cx = host.cx();
        let same = host
            .bitbucket
            .pull_request(&cx, &shop, 7)
            .await
            .unwrap()
            .unwrap();
        assert!(!same.from_fork);
        assert_eq!(same.head_sha, head, "the short hash is resolved");
        assert_eq!(same.state, "open");
        let fork = host
            .bitbucket
            .pull_request(&cx, &shop, 8)
            .await
            .unwrap()
            .unwrap();
        assert!(fork.from_fork);
        assert_eq!(fork.state, "merged");
        assert!(
            host.bitbucket
                .pull_request(&cx, &shop, 9)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            host.bitbucket
                .author_permission(&cx, &shop, "mallory")
                .await
                .unwrap(),
            RepoPermission::Unknown
        );
        let lease = host
            .bitbucket
            .clone_credential(&cx, &shop, time::Duration::hours(3))
            .await
            .unwrap();
        assert!(!lease.narrowed && lease.read_only);
        assert_eq!(lease.url, format!("{}/acme/shop.git", host.base));
        let CloneAuth::Header { value, .. } = &lease.auth else {
            panic!("a header");
        };
        let pair = base64::engine::general_purpose::STANDARD
            .decode(value.strip_prefix("Basic ").unwrap())
            .unwrap();
        assert_eq!(
            String::from_utf8(pair).unwrap(),
            format!("x-token-auth:{}", super::ADMIN)
        );
        assert!(!format!("{lease:?}").contains(super::ADMIN));
    }

    /// Decision 4 for Bitbucket: an access token, an app password and a workspace token (which
    /// lists nothing as a member) all link and list; a refused credential does not; a
    /// connection naming another address is refused.
    #[tokio::test]
    async fn credentials_link_list_and_stay_on_bitbucket() {
        let host = BitbucketHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let app_password = Credential::Basic {
            user: APP_USER.into(),
            password: APP_PASSWORD.into(),
        };
        for credential in [token(super::ADMIN), token(WORKSPACE), app_password] {
            let cx = SourceCx::new(ever_one_core::WorkspaceId::new(), "con_x", credential);
            let proof = host
                .bitbucket
                .verify_link(AccountId::new(), &cx)
                .await
                .unwrap();
            assert!(proof.label.ends_with("on Bitbucket"), "{proof:?}");
            let listed = host
                .bitbucket
                .source_repos(&cx, Some("sho"), 1)
                .await
                .unwrap();
            assert!(listed.iter().any(|r| r.name == "shop"), "{listed:?}");
        }
        let wrong = SourceCx::new(ever_one_core::WorkspaceId::new(), "con_x", token("nope"));
        assert!(matches!(
            host.bitbucket.verify_link(AccountId::new(), &wrong).await,
            Err(OneError::Forbidden(_))
        ));
        let elsewhere = SourceCx {
            base_url: Some("https://bitbucket.internal".into()),
            ..host.cx()
        };
        assert!(matches!(
            host.bitbucket.repo_info(&elsewhere, &shop).await,
            Err(OneError::Invalid(_))
        ));
    }

    /// Listings follow Bitbucket's `next` addresses (more than one page of branches).
    #[tokio::test]
    async fn listings_follow_their_pages() {
        let host = BitbucketHost::start().await;
        let repo = host.create_repo("many", &[("a.txt", "a")]).await.unwrap();
        for i in 0..130 {
            host.commit(&repo, &format!("b{i:03}"), &[("x.txt", Some("x"))], "x")
                .await
                .unwrap();
        }
        let branches = host
            .bitbucket
            .source_branches(&host.cx(), &repo)
            .await
            .unwrap();
        assert_eq!(branches.len(), 131, "main and 130 more");
    }
}
