//! A stand-in for the Gitea / Forgejo API v1 (tests only; feature `standin` lets the server's
//! end-to-end suite start one): the routes the provider calls, in front of the conformance kit's
//! in-memory host. A reader cannot manage webhooks, and every hook keeps the body it was created
//! with, so a test can assert the secret and the events.
//!
//! Tests never call a real instance (CI containers do, later).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ever_one_vcs_api::conformance::model::{MemComment, MemRepo, MemStatus, MemoryHost};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

/// A token of an administrator of every repository.
pub const ADMIN: &str = "gta-admin";
/// A token that reads everything and manages nothing.
pub const READER: &str = "gta-reader";
/// The OAuth application registered on the stand-in.
pub const OAUTH_CLIENT: &str = "gt-oauth-client";
/// Its client secret (a test value).
pub const OAUTH_SECRET: &str = "gt-oauth-secret-test-value";
/// How its access tokens start: `gto-admin-<expiry in unix seconds>-<n>`, the administrator's.
const OAUTH_ACCESS: &str = "gto-admin-";

/// A repository webhook as it was created.
#[derive(Debug, Clone)]
pub struct StandinHook {
    /// The host's id.
    pub id: i64,
    /// The repository.
    pub repository: u64,
    /// The body it was created (or last updated) with.
    pub body: Value,
}

/// A repository deploy key as it was added.
#[derive(Debug, Clone)]
pub struct StandinKey {
    /// The host's id.
    pub id: i64,
    /// The repository.
    pub repository: u64,
    /// The body it was added with (`title`, `key`, `read_only`).
    pub body: Value,
}

/// The stand-in's state.
#[derive(Clone, Default)]
pub struct Standin {
    /// The repositories.
    pub host: MemoryHost,
    hooks: Arc<Mutex<Vec<StandinHook>>>,
    keys: Arc<Mutex<Vec<StandinKey>>>,
    oauth: Arc<Mutex<Oauth>>,
}

/// The OAuth application's state: codes waiting for their exchange, live refresh tokens.
#[derive(Default)]
struct Oauth {
    /// code -> (redirect URI, PKCE challenge).
    codes: BTreeMap<String, (String, String)>,
    refresh: BTreeSet<String>,
    issued: u64,
    refreshed: u64,
    /// The access tokens' life in seconds (`0`: an hour, Gitea's default).
    life: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    Admin,
    Reader,
    Anonymous,
}

fn status(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({ "message": message }))).into_response()
}

fn not_found() -> Response {
    status(StatusCode::NOT_FOUND, "not found")
}

fn caller(headers: &HeaderMap) -> Result<Caller, Response> {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return Ok(Caller::Anonymous);
    };
    let token = value
        .strip_prefix("token ")
        .or_else(|| value.strip_prefix("Bearer "))
        .unwrap_or(value);
    match token {
        ADMIN => Ok(Caller::Admin),
        READER => Ok(Caller::Reader),
        _ => match token
            .strip_prefix(OAUTH_ACCESS)
            .and_then(|rest| rest.split('-').next())
            .and_then(|at| at.parse::<i64>().ok())
        {
            Some(at) if at > time::OffsetDateTime::now_utc().unix_timestamp() => Ok(Caller::Admin),
            Some(_) => Err(status(StatusCode::UNAUTHORIZED, "token is expired")),
            None => Err(status(StatusCode::UNAUTHORIZED, "invalid token")),
        },
    }
}

fn repo_json(r: &MemRepo) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "full_name": r.full_name(),
        "owner": { "login": r.owner },
        "private": r.private,
        "default_branch": r.default_branch,
        "html_url": format!("https://gitea.example/{}", r.full_name()),
        "ssh_url": format!("ssh://git@gitea.example:2222/{}.git", r.full_name()),
    })
}

impl Standin {
    /// Every deploy key that exists now.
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

    /// Access tokens the OAuth application issues from now on live `seconds`.
    pub fn set_token_life(&self, seconds: i64) {
        self.oauth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .life = seconds;
    }

    /// The instance forgets every refresh token (an administrator revoked the application's
    /// grants): renewing is refused from now on.
    pub fn revoke_grants(&self) {
        self.oauth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refresh
            .clear();
    }

    /// How many times a refresh token was exchanged.
    #[must_use]
    pub fn refreshes(&self) -> u64 {
        self.oauth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refreshed
    }

    fn readable(&self, who: Caller, owner: &str, name: &str) -> Result<MemRepo, Response> {
        let repo = self.host.repo(owner, name).ok_or_else(not_found)?;
        if repo.private && who == Caller::Anonymous {
            return Err(not_found());
        }
        Ok(repo)
    }
}

async fn user(headers: HeaderMap) -> Response {
    match caller(&headers) {
        Ok(Caller::Admin) => Json(json!({ "id": 1, "login": "gt-admin" })).into_response(),
        Ok(Caller::Reader) => Json(json!({ "id": 2, "login": "gt-reader" })).into_response(),
        Ok(Caller::Anonymous) => status(StatusCode::UNAUTHORIZED, "token is required"),
        Err(refused) => refused,
    }
}

fn listed(
    s: &Standin,
    query: &BTreeMap<String, String>,
    headers: &HeaderMap,
    search: bool,
) -> Response {
    let who = match caller(headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let q = query.get("q").map(|q| q.to_lowercase());
    let repos: Vec<Value> = s
        .host
        .repos()
        .iter()
        .filter(|r| who != Caller::Anonymous || !r.private)
        .filter(|r| q.as_ref().is_none_or(|q| r.name.to_lowercase().contains(q)))
        .map(repo_json)
        .collect();
    if search {
        Json(json!({ "ok": true, "data": repos })).into_response()
    } else {
        Json(Value::Array(repos)).into_response()
    }
}

async fn search(
    State(s): State<Standin>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    listed(&s, &query, &headers, true)
}

async fn user_repos(
    State(s): State<Standin>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    listed(&s, &query, &headers, false)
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

fn commit_json(r: &MemRepo, sha: &str, files: bool) -> Option<Value> {
    let c = r.commit(sha)?;
    let mut out = json!({
        "sha": c.sha,
        "html_url": format!("https://gitea.example/{}/commit/{}", r.full_name(), c.sha),
        "commit": {
            "message": c.message,
            "author": { "name": c.author, "date": c.at.format(&Rfc3339).unwrap_or_default() },
        },
    });
    if files
        && let Some(parent) = &c.parent
        && let Some(diff) = r.compare(parent, sha)
    {
        let mut list = Vec::new();
        for (paths, status) in [
            (&diff.added, "added"),
            (&diff.modified, "modified"),
            (&diff.removed, "removed"),
        ] {
            list.extend(
                paths
                    .iter()
                    .map(|p| json!({ "filename": p, "status": status })),
            );
        }
        out["files"] = Value::Array(list);
    }
    Some(out)
}

fn pull_json(s: &Standin, r: &MemRepo, number: &str) -> Option<Value> {
    let p = r.pulls.get(&number.parse().ok()?)?;
    let head = if p.head_repo.eq_ignore_ascii_case(&r.full_name()) {
        Some(r.id)
    } else {
        p.head_repo
            .split_once('/')
            .and_then(|(o, n)| s.host.repo(o, n))
            .map(|fork| fork.id)
    };
    Some(json!({
        "number": p.number,
        "title": p.title,
        "state": if p.state == "open" { "open" } else { "closed" },
        "merged": p.state == "merged",
        "draft": p.draft,
        "user": { "login": p.author },
        "labels": p.labels.iter().map(|l| json!({ "name": l })).collect::<Vec<_>>(),
        "head": { "sha": p.head_sha, "ref": p.head_ref,
                  "repo": head.map(|id| json!({ "id": id, "full_name": p.head_repo })) },
        "base": { "ref": p.base_ref, "repo": { "id": r.id, "full_name": r.full_name() } },
    }))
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
        return status(StatusCode::FORBIDDEN, "must be a repository admin");
    }
    let id = id.and_then(|id| id.parse::<i64>().ok());
    let mut hooks = s.hooks.lock().unwrap_or_else(PoisonError::into_inner);
    match (method.as_str(), id) {
        ("GET", None) => Json(Value::Array(
            hooks
                .iter()
                .filter(|h| h.repository == r.id)
                .map(|h| json!({ "id": h.id, "config": { "url": h.body["config"]["url"] } }))
                .collect(),
        ))
        .into_response(),
        ("POST", None) => {
            let id = i64::try_from(hooks.len()).unwrap_or(0) + 1;
            hooks.push(StandinHook {
                id,
                repository: r.id,
                body: body.clone(),
            });
            (StatusCode::CREATED, Json(json!({ "id": id }))).into_response()
        }
        ("PATCH", Some(id)) => match hooks
            .iter_mut()
            .find(|h| h.id == id && h.repository == r.id)
        {
            Some(hook) => {
                // A patch replaces what it names.
                if let (Some(old), Some(new)) = (hook.body.as_object_mut(), body.as_object()) {
                    old.extend(new.clone());
                }
                Json(json!({ "id": id })).into_response()
            }
            None => not_found(),
        },
        ("DELETE", Some(id)) => {
            let before = hooks.len();
            hooks.retain(|h| !(h.id == id && h.repository == r.id));
            if hooks.len() == before {
                not_found()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        _ => not_found(),
    }
}

/// A repository's deploy keys: added and removed by its admins.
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
                return status(StatusCode::UNPROCESSABLE_ENTITY, "a key is required");
            }
            let id = keys.iter().map(|k| k.id).max().unwrap_or(0) + 1;
            keys.push(StandinKey {
                id,
                repository: r.id,
                body: body.clone(),
            });
            (StatusCode::CREATED, Json(json!({ "id": id }))).into_response()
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

/// A repository's commit statuses: set by whoever may write.
fn statuses(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    sha: &str,
    body: &Value,
) -> Response {
    if method != Method::POST {
        return not_found();
    }
    if who != Caller::Admin {
        return status(StatusCode::FORBIDDEN, "must have write access");
    }
    let state = match body["state"].as_str() {
        Some(state @ ("pending" | "success" | "failure" | "error")) => state,
        // Gitea's own fifth state: the contract's failure.
        Some("warning") => "failure",
        _ => return status(StatusCode::UNPROCESSABLE_ENTITY, "a state is required"),
    };
    let Some(context) = body["context"].as_str() else {
        return status(StatusCode::UNPROCESSABLE_ENTITY, "a context is required");
    };
    let made = MemStatus {
        sha: sha.to_owned(),
        context: context.to_owned(),
        state: state.to_owned(),
        target_url: body["target_url"].as_str().map(str::to_owned),
        description: body["description"].as_str().unwrap_or_default().to_owned(),
    };
    if !s.host.set_status(&r.owner, &r.name, made) {
        return status(StatusCode::NOT_FOUND, "commit does not exist");
    }
    (
        StatusCode::CREATED,
        Json(json!({ "context": context, "status": state })),
    )
        .into_response()
}

fn comment_json(c: &MemComment) -> Value {
    json!({ "id": c.id, "body": c.body, "user": { "login": c.author } })
}

/// A pull request's comments (issue comments): `<n>/comments` and `comments/<id>`.
fn issue_comments(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    tail: &str,
    query: &BTreeMap<String, String>,
    body: &Value,
) -> Response {
    let login = match who {
        Caller::Admin => "gt-admin",
        Caller::Reader => "gt-reader",
        Caller::Anonymous => "",
    };
    let writes = who == Caller::Admin;
    let text = body["body"].as_str().unwrap_or_default();
    if let Some(id) = tail.strip_prefix("comments/") {
        if method != Method::PATCH {
            return not_found();
        }
        if !writes {
            return status(StatusCode::FORBIDDEN, "must have write access");
        }
        let Ok(id) = id.parse::<u64>() else {
            return not_found();
        };
        return match s.host.edit_comment(&r.owner, &r.name, id, text) {
            Some(c) => Json(comment_json(&c)).into_response(),
            None => not_found(),
        };
    }
    let Some(number) = tail
        .strip_suffix("/comments")
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| r.pulls.contains_key(n))
    else {
        return not_found();
    };
    match method.as_str() {
        "GET" => {
            let size = query
                .get("limit")
                .and_then(|l| l.parse::<usize>().ok())
                .filter(|l| *l > 0)
                .unwrap_or(30);
            let page = query
                .get("page")
                .and_then(|p| p.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            Json(Value::Array(
                s.host
                    .comments(&r.owner, &r.name, number)
                    .iter()
                    .skip((page - 1) * size)
                    .take(size)
                    .map(comment_json)
                    .collect(),
            ))
            .into_response()
        }
        "POST" if writes => match s.host.add_comment(&r.owner, &r.name, number, login, text) {
            Some(id) => {
                (StatusCode::CREATED, Json(json!({ "id": id, "body": text }))).into_response()
            }
            None => not_found(),
        },
        "POST" => status(StatusCode::FORBIDDEN, "must have write access"),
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
    let after = |prefix: &str| -> Option<Option<&str>> {
        if rest == prefix {
            Some(None)
        } else {
            rest.strip_prefix(prefix)
                .and_then(|r| r.strip_prefix('/'))
                .map(Some)
        }
    };
    if let Some(name) = after("branches") {
        let one =
            |(name, sha): (&String, &String)| json!({ "name": name, "commit": { "id": sha } });
        return match name {
            None => Json(Value::Array(r.branches.iter().map(one).collect())).into_response(),
            Some(name) => match r.branches.get_key_value(name) {
                Some(found) => Json(one(found)).into_response(),
                None => not_found(),
            },
        };
    }
    if let Some(name) = after("tags") {
        let one = |(name, sha): &(String, String)| json!({ "name": name, "id": format!("{:040x}", name.len()), "commit": { "sha": sha } });
        return match name {
            // Newest first.
            None => Json(Value::Array(r.tags.iter().rev().map(one).collect())).into_response(),
            Some(name) => match r.tags.iter().rev().find(|(t, _)| t == name) {
                Some(found) => Json(one(found)).into_response(),
                None => not_found(),
            },
        };
    }
    if let Some(Some(sha)) = after("git/commits") {
        return match commit_json(&r, sha, false) {
            Some(v) => Json(v).into_response(),
            None => not_found(),
        };
    }
    if let Some(Some(sha)) = after("git/trees") {
        let Some(tree) = r.tree(sha) else {
            return not_found();
        };
        let entries: Vec<Value> = tree
            .iter()
            .map(|e| {
                if e.dir {
                    json!({ "path": e.path, "mode": "040000", "type": "tree" })
                } else {
                    json!({ "path": e.path, "mode": "100644", "type": "blob", "size": e.size })
                }
            })
            .collect();
        return Json(
            json!({ "sha": sha, "tree": entries, "truncated": false, "page": 1,
                            "total_count": entries.len() }),
        )
        .into_response();
    }
    for (prefix, raw) in [("contents", false), ("raw", true)] {
        if let Some(Some(path)) = after(prefix) {
            let Some(sha) = query.get("ref").and_then(|at| r.resolve(at)) else {
                return not_found();
            };
            return match r.blob(&sha, path) {
                Some(content) if raw => content.to_owned().into_response(),
                Some(content) => Json(json!({
                    "type": "file",
                    "path": path,
                    "size": content.len(),
                    "encoding": "base64",
                    "content": STANDARD.encode(content),
                }))
                .into_response(),
                None => not_found(),
            };
        }
    }
    if let Some(Some(range)) = after("compare") {
        let Some((base, head)) = range.split_once("...") else {
            return not_found();
        };
        // The commits from `head` back to `base`, each with its own files.
        let mut commits = Vec::new();
        let mut at = Some(head.to_owned());
        while let Some(sha) = at.filter(|sha| sha != base) {
            let Some(commit) = commit_json(&r, &sha, true) else {
                return not_found();
            };
            commits.push(commit);
            at = r.commit(&sha).and_then(|c| c.parent.clone());
        }
        return Json(json!({ "total_commits": commits.len(), "commits": commits })).into_response();
    }
    if let Some(Some(number)) = after("pulls") {
        return match pull_json(&s, &r, number) {
            Some(v) => Json(v).into_response(),
            None => not_found(),
        };
    }
    if let Some(Some(sha)) = after("statuses") {
        return statuses(&s, who, &r, &method, sha, &body);
    }
    if let Some(Some(tail)) = after("issues") {
        return issue_comments(&s, who, &r, &method, tail, &query, &body);
    }
    if let Some(login) = rest
        .strip_prefix("collaborators/")
        .and_then(|l| l.strip_suffix("/permission"))
    {
        return match r.permissions.get(login) {
            Some(permission) => Json(json!({ "permission": permission })).into_response(),
            None => not_found(),
        };
    }
    if let Some(id) = after("hooks") {
        return hooks(&s, who, &r, &method, id, &body);
    }
    if let Some(id) = after("keys") {
        return keys(&s, who, &r, &method, id, &body);
    }
    not_found()
}

fn oauth_error(code: &str, description: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": code, "error_description": description })),
    )
        .into_response()
}

/// The authorization page: the person (the administrator) consents at once, and the stand-in
/// sends them back to the application's callback with a code.
async fn oauth_authorize(
    State(s): State<Standin>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let field = |k: &str| q.get(k).map(String::as_str).unwrap_or_default();
    if field("client_id") != OAUTH_CLIENT {
        return oauth_error("unauthorized_client", "unknown client");
    }
    if field("response_type") != "code"
        || field("code_challenge_method") != "S256"
        || field("code_challenge").is_empty()
    {
        return oauth_error("invalid_request", "a code with an S256 challenge");
    }
    let Ok(mut back) = url::Url::parse(field("redirect_uri")) else {
        return oauth_error("invalid_request", "redirect_uri");
    };
    let code = {
        let mut oauth = s.oauth.lock().unwrap_or_else(PoisonError::into_inner);
        oauth.issued += 1;
        let code = format!("gtc-{}", oauth.issued);
        oauth.codes.insert(
            code.clone(),
            (
                field("redirect_uri").to_owned(),
                field("code_challenge").to_owned(),
            ),
        );
        code
    };
    back.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", field("state"));
    (
        StatusCode::FOUND,
        [(axum::http::header::LOCATION, back.to_string())],
    )
        .into_response()
}

/// `base64url(sha256(verifier))`, the S256 challenge.
fn challenge_of(verifier: &str) -> String {
    let hex = ever_one_crypto::sigv4::sha256_hex(verifier.as_bytes());
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The token endpoint: an authorization code (with its PKCE verifier) or a refresh token, for
/// a grant. Refresh tokens rotate: the one used is spent.
async fn oauth_token(State(s): State<Standin>, body: Bytes) -> Response {
    let form: BTreeMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();
    let field = |k: &str| form.get(k).map(String::as_str).unwrap_or_default();
    if field("client_id") != OAUTH_CLIENT || field("client_secret") != OAUTH_SECRET {
        return oauth_error("invalid_client", "client authentication failed");
    }
    let mut oauth = s.oauth.lock().unwrap_or_else(PoisonError::into_inner);
    match field("grant_type") {
        "authorization_code" => {
            let Some((redirect, challenge)) = oauth.codes.remove(field("code")) else {
                return oauth_error("invalid_grant", "unknown or used code");
            };
            if redirect != field("redirect_uri") {
                return oauth_error("invalid_grant", "redirect_uri differs");
            }
            if challenge_of(field("code_verifier")) != challenge {
                return oauth_error("invalid_grant", "the PKCE verifier does not match");
            }
        }
        "refresh_token" => {
            if !oauth.refresh.remove(field("refresh_token")) {
                return oauth_error("invalid_grant", "unknown or used refresh token");
            }
            oauth.refreshed += 1;
        }
        _ => return oauth_error("unsupported_grant_type", "code or refresh_token"),
    }
    oauth.issued += 1;
    let life = if oauth.life > 0 { oauth.life } else { 3600 };
    let at = time::OffsetDateTime::now_utc().unix_timestamp() + life;
    let refresh = format!("gtr-{}", oauth.issued);
    oauth.refresh.insert(refresh.clone());
    Json(json!({
        "access_token": format!("{OAUTH_ACCESS}{at}-{}", oauth.issued),
        "token_type": "bearer",
        "expires_in": life,
        "refresh_token": refresh,
    }))
    .into_response()
}

/// The stand-in's routes (under `/api/v1`, as the provider calls them, and the OAuth
/// application's two pages).
pub fn router(s: Standin) -> Router {
    Router::new()
        .route("/login/oauth/authorize", get(oauth_authorize))
        .route("/login/oauth/access_token", post(oauth_token))
        .route("/api/v1/user", get(user))
        .route("/api/v1/user/repos", get(user_repos))
        .route("/api/v1/repos/search", get(search))
        .route("/api/v1/repos/{owner}/{repo}", get(repo))
        .route("/api/v1/repos/{owner}/{repo}/{*rest}", any(repo_rest))
        .with_state(s)
}

/// Starts a stand-in on a loopback port; its base URL and state.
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
    pub(crate) struct GiteaHost {
        pub(crate) standin: Standin,
        pub(crate) gitea: crate::Gitea,
        pub(crate) base: String,
        token: String,
        workspace: WorkspaceId,
    }

    impl GiteaHost {
        pub(crate) async fn start() -> Self {
            let (base, standin) = super::serve().await.expect("a loopback port");
            Self {
                // A loopback installation: `http` to this machine is allowed, as in development.
                gitea: crate::Gitea::new(
                    true,
                    false,
                    None,
                    PublicUrl("https://one.example".into()),
                )
                .expect("a client"),
                standin,
                base,
                token: ADMIN.into(),
                workspace: WorkspaceId::new(),
            }
        }

        pub(crate) fn with_token(mut self, token: &str) -> Self {
            token.clone_into(&mut self.token);
            self
        }
    }

    #[async_trait]
    impl ScriptedHost for GiteaHost {
        fn provider(&self) -> Arc<dyn VcsProvider> {
            Arc::new(self.gitea.clone())
        }

        fn cx(&self) -> SourceCx {
            let credential = if self.token.is_empty() {
                Credential::None
            } else {
                Credential::Token {
                    value: self.token.clone(),
                    refresh: None,
                    expires_at: None,
                    user: None,
                }
            };
            let mut cx = SourceCx::new(self.workspace, "con_standin", credential);
            cx.base_url = Some(self.base.clone());
            cx
        }

        async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
            let repo = self.standin.host.create("acme", name, files);
            Ok(RepoRef {
                host: "gitea".into(),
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
ever_one_vcs_api::vcs_conformance!(async { Some(host::GiteaHost::start().await) });
#[cfg(test)]
ever_one_vcs_api::vcs_conformance_feedback!(async { Some(host::GiteaHost::start().await) });

#[cfg(test)]
mod tests {
    use ever_one_core::OneError;
    use ever_one_vcs_api::conformance::ScriptedHost as _;
    use ever_one_vcs_api::conformance::model::MemPull;
    use ever_one_vcs_api::{
        CloneAuth, HookEvent, HookSpec, RepoPermission, SourceCx, VcsProvider as _,
    };

    use super::host::GiteaHost;
    use super::{OAUTH_CLIENT, OAUTH_SECRET, READER};

    /// The person consents on the authorization page: the code the stand-in sends back.
    async fn consent(page: &str) -> String {
        let back = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(page)
            .send()
            .await
            .unwrap();
        let location = back.headers()["location"].to_str().unwrap().to_owned();
        url::Url::parse(&location)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned()
    }

    /// Decision 13: a read-only deploy key is added only when the instance's SSH host key is
    /// known (the connection's `host_key`), by an admin; the repository's clones then go over SSH
    /// with that key and the server's `known_hosts` line, narrowed to the one repository; a
    /// checkout with private submodules keeps the token; the key is removed again.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one scenario: refused without a host key or rights, added, leased, removed"
    )]
    async fn deploy_keys_need_a_known_host_key_and_clone_over_ssh() {
        use ever_one_vcs_api::{Credential, HostKey, KeyRef};

        assert_eq!(
            crate::ssh_server("git@codeberg.org:acme/shop.git"),
            Some(("codeberg.org".into(), "codeberg.org".into()))
        );
        assert_eq!(
            crate::ssh_server("ssh://git@git.acme.dev:2222/a/b.git").map(|s| s.1),
            Some("[git.acme.dev]:2222".into())
        );
        for bad in ["https://git.acme.dev/a/b.git", "ssh://git@:22/a", "nohost"] {
            assert!(crate::ssh_server(bad).is_none(), "{bad}");
        }

        let host = GiteaHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let public =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIVIC02vnjFyL+I4RHfvIGNtOgJMe769VTF1VR4EB3ZB";
        let unknown = host
            .gitea
            .add_deploy_key(&host.cx(), &shop, public, true)
            .await
            .unwrap_err();
        assert!(matches!(unknown, OneError::NotConfigured(_)), "{unknown}");
        assert!(host.standin.keys().is_empty());

        let server_key = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBL2pDxWr18SoiDJCGZ5LmxPygTlPu+cCKSkpqkvCyQzl5xmIMeKNdfdBpfbCGDPoZQghePzFZkKJNR/v9Win3Sc=";
        let mut cx = host.cx();
        cx.host_key = Some(server_key.into());
        let proof = host
            .gitea
            .verify_link(ever_one_core::AccountId::new(), &cx)
            .await
            .unwrap();
        assert_eq!(proof.host_key, HostKey::from_openssh(server_key));
        let mut bad = host.cx();
        bad.host_key = Some("SHA256:abc".into());
        assert!(
            host.gitea
                .verify_link(ever_one_core::AccountId::new(), &bad)
                .await
                .unwrap_err()
                .to_string()
                .contains("invalid-host-key")
        );

        let reader = GiteaHost::start().await.with_token(READER);
        let api = reader.create_repo("api", &[("a.txt", "a")]).await.unwrap();
        let mut reader_cx = reader.cx();
        reader_cx.host_key = Some(server_key.into());
        let refused = reader
            .gitea
            .add_deploy_key(&reader_cx, &api, public, true)
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");

        let added = host
            .gitea
            .add_deploy_key(&cx, &shop, public, true)
            .await
            .unwrap();
        let keys = host.standin.keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].body["read_only"], true);
        assert_eq!(keys[0].body["key"], public);
        assert_eq!(
            added.fingerprint,
            "SHA256:mIlxA9k46MmM6qdJOdMnAQpzGxF4WIVVL+fj+wZbw0g"
        );

        cx.repo_credential = Some(Credential::SshKey {
            private: "-----BEGIN OPENSSH PRIVATE KEY----- test".into(),
            public: public.into(),
        });
        let lease = host
            .gitea
            .clone_credential(&cx, &shop, time::Duration::minutes(10))
            .await
            .unwrap();
        assert_eq!(lease.url, "ssh://git@gitea.example:2222/acme/shop.git");
        assert!(lease.narrowed);
        let CloneAuth::SshKey { known_hosts, .. } = &lease.auth else {
            panic!("an SSH lease: {lease:?}");
        };
        assert_eq!(
            known_hosts.as_deref(),
            Some(format!("[gitea.example]:2222 {server_key}").as_str())
        );
        let with_submodules = host
            .gitea
            .clone_credential_with(
                &cx,
                &shop,
                std::slice::from_ref(&shop),
                time::Duration::minutes(10),
            )
            .await
            .unwrap();
        assert!(matches!(with_submodules.auth, CloneAuth::Header { .. }));
        assert!(!with_submodules.narrowed);

        host.gitea
            .remove_deploy_key(&cx, &shop, &added)
            .await
            .unwrap();
        assert!(host.standin.keys().is_empty());
        host.gitea
            .remove_deploy_key(
                &cx,
                &shop,
                &KeyRef {
                    external_id: Some("99".into()),
                    fingerprint: String::new(),
                },
            )
            .await
            .unwrap();
    }

    /// Decision 10: a connection's OAuth application. The authorization page carries the
    /// application, the callback, the state and an S256 challenge; the code is exchanged with
    /// its verifier for a grant the API accepts; a grant about to lapse is renewed (the refresh
    /// token rotates); a wrong verifier and a spent refresh token are refused (authorize again).
    #[tokio::test]
    async fn an_oauth_application_is_authorized_renewed_and_refused_when_spent() {
        use ever_one_vcs_api::Credential;

        let host = GiteaHost::start().await;
        host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let mut cx = host.cx();
        cx.credential = Credential::OauthApp {
            client_id: OAUTH_CLIENT.into(),
            client_secret: OAUTH_SECRET.into(),
            grant: None,
        };
        let early = host
            .gitea
            .verify_link(ever_one_core::AccountId::new(), &cx)
            .await
            .unwrap_err();
        assert!(early.to_string().contains("needs-reconnect"), "{early}");

        let verifier = "v".repeat(43);
        let challenge = super::challenge_of(&verifier);
        let callback = "https://one.example/v1/sources/oauth/callback";
        let page = host
            .gitea
            .oauth_authorize_url(&cx, callback, "st-1", &challenge)
            .unwrap()
            .unwrap();
        assert!(
            page.starts_with(&format!("{}/login/oauth/authorize?", host.base)),
            "{page}"
        );
        let query: std::collections::BTreeMap<String, String> = url::Url::parse(&page)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(query["client_id"], OAUTH_CLIENT);
        assert_eq!(query["redirect_uri"], callback);
        assert_eq!(query["state"], "st-1");
        assert_eq!(query["code_challenge"], challenge);
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["scope"], "write:repository read:user");

        // A code with the wrong verifier is refused.
        let code = consent(&page).await;
        let wrong = host
            .gitea
            .oauth_exchange(&cx, &code, &"w".repeat(43), callback)
            .await
            .unwrap_err();
        assert!(matches!(wrong, OneError::Forbidden(_)), "{wrong}");

        let code = consent(&page).await;
        cx.credential = host
            .gitea
            .oauth_exchange(&cx, &code, &verifier, callback)
            .await
            .unwrap();
        let proof = host
            .gitea
            .verify_link(ever_one_core::AccountId::new(), &cx)
            .await
            .unwrap();
        assert_eq!(proof.login.as_deref(), Some("gt-admin"));
        assert!(
            host.gitea.refresh(&cx).await.unwrap().is_none(),
            "a fresh grant"
        );

        // About to lapse: renewed, and the refresh token rotates.
        let Credential::OauthApp {
            grant: Some(grant), ..
        } = &mut cx.credential
        else {
            panic!("a grant");
        };
        let spent = grant.refresh.clone().unwrap();
        grant.expires_at = Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(30));
        let renewed = host.gitea.refresh(&cx).await.unwrap().expect("renewed");
        assert_eq!(host.standin.refreshes(), 1);
        let Credential::OauthApp {
            grant: Some(fresh), ..
        } = &renewed
        else {
            panic!("a grant");
        };
        assert_ne!(fresh.refresh.as_deref(), Some(spent.as_str()));
        let mut renewed_cx = cx.clone();
        renewed_cx.credential = renewed.clone();
        assert!(
            host.gitea
                .verify_link(ever_one_core::AccountId::new(), &renewed_cx)
                .await
                .is_ok()
        );

        // The spent refresh token is refused: a person authorizes again.
        let refused = host.gitea.refresh(&cx).await.unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");
    }

    /// Decision 10: the webhook is created once, of type `gitea`, with One's own secret, and
    /// updated in place; a token without admin rights is refused.
    #[tokio::test]
    async fn hooks_are_installed_once_with_our_secret() {
        let host = GiteaHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let spec = |secret: &str| HookSpec {
            id: "hk_01J9W6ZZZZZZZZZZZZZZZZZZZZ".into(),
            secret: secret.into(),
            events: vec![HookEvent::Push, HookEvent::Tag, HookEvent::PullRequest],
        };
        let installed = host
            .gitea
            .install_webhook(&host.cx(), &shop, &spec("s3cret-one"))
            .await
            .unwrap();
        assert_eq!(
            installed.url,
            "https://one.example/v1/hooks/gitea/hk_01J9W6ZZZZZZZZZZZZZZZZZZZZ"
        );
        let hooks = host.standin.hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].body["type"], "gitea");
        assert_eq!(hooks[0].body["config"]["secret"], "s3cret-one");
        assert_eq!(hooks[0].body["config"]["content_type"], "json");
        let events = hooks[0].body["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e == "push") && events.iter().any(|e| e == "pull_request"));
        let again = host
            .gitea
            .install_webhook(&host.cx(), &shop, &spec("s3cret-two"))
            .await
            .unwrap();
        assert_eq!(again.external_id, installed.external_id);
        let hooks = host.standin.hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].body["config"]["secret"], "s3cret-two");

        let reader = GiteaHost::start().await.with_token(READER);
        let repo = reader.create_repo("api", &[("a.txt", "a")]).await.unwrap();
        let refused = reader
            .gitea
            .install_webhook(&reader.cx(), &repo, &spec("x"))
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");

        host.gitea
            .remove_webhook(&host.cx(), &shop, &installed)
            .await
            .unwrap();
        assert!(host.standin.hooks().is_empty());
        host.gitea
            .remove_webhook(&host.cx(), &shop, &installed)
            .await
            .unwrap();
    }

    /// Decision 22 and A-H08-12: pull requests and the author's permission through the
    /// connection; clones use the connection's token and say it is not narrowed, from
    /// `internal_url` when there is one.
    #[tokio::test]
    async fn pull_requests_permissions_and_clones_use_the_connection() {
        let host = GiteaHost::start().await;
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
            labels: vec!["preview".into()],
        };
        host.standin.host.update("acme", "shop", |r| {
            r.pulls.insert(7, pull(7, "acme/shop", "open"));
            r.pulls.insert(8, pull(8, "mallory/shop", "merged"));
            r.permissions.insert("ada".into(), "admin".into());
            r.permissions.insert("mallory".into(), "read".into());
        });
        let cx = host.cx();
        let same = host
            .gitea
            .pull_request(&cx, &shop, 7)
            .await
            .unwrap()
            .unwrap();
        assert!(!same.from_fork);
        assert_eq!((same.state.as_str(), same.labels.len()), ("open", 1));
        let fork = host
            .gitea
            .pull_request(&cx, &shop, 8)
            .await
            .unwrap()
            .unwrap();
        assert!(fork.from_fork);
        assert_eq!(fork.state, "merged");
        assert!(
            host.gitea
                .pull_request(&cx, &shop, 9)
                .await
                .unwrap()
                .is_none()
        );
        for (login, want) in [
            ("ada", RepoPermission::Admin),
            ("mallory", RepoPermission::Read),
            ("stranger", RepoPermission::None),
        ] {
            assert_eq!(
                host.gitea
                    .author_permission(&cx, &shop, login)
                    .await
                    .unwrap(),
                want,
                "{login}"
            );
        }
        let lease = host
            .gitea
            .clone_credential(&cx, &shop, time::Duration::hours(3))
            .await
            .unwrap();
        assert!(!lease.narrowed && lease.read_only);
        assert!(matches!(lease.auth, CloneAuth::Header { .. }));
        assert_eq!(lease.url, format!("{}/acme/shop.git", host.base));
        assert!(!format!("{lease:?}").contains(super::ADMIN));
        let internal = SourceCx {
            internal_url: Some("https://git.internal:3000/".into()),
            ..host.cx()
        };
        let lease = host
            .gitea
            .clone_credential(&internal, &shop, time::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(lease.url, "https://git.internal:3000/acme/shop.git");
    }

    /// A-H08-8 (Gitea): an instance on a private or loopback address is refused on a hosted
    /// installation; the same address works where it is allowed (the control).
    #[tokio::test]
    async fn private_instances_are_refused_unless_allowed() {
        let host = GiteaHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let hosted = crate::Gitea::new(
            false,
            false,
            None,
            ever_one_http_api::PublicUrl("https://one.example".into()),
        )
        .unwrap();
        for base in [
            host.base.clone(),
            "https://10.0.0.7".into(),
            "https://[::1]".into(),
        ] {
            let cx = SourceCx {
                base_url: Some(base.clone()),
                ..host.cx()
            };
            let refused = hosted.repo_info(&cx, &shop).await.unwrap_err();
            assert!(
                matches!(&refused, OneError::Invalid(why) if why.starts_with("network-refused")),
                "{base}: {refused}"
            );
        }
        assert!(
            host.gitea
                .repo_info(&host.cx(), &shop)
                .await
                .unwrap()
                .is_some()
        );
        let nowhere = SourceCx {
            base_url: None,
            ..host.cx()
        };
        assert!(host.gitea.repo_info(&nowhere, &shop).await.is_err());
    }
}
