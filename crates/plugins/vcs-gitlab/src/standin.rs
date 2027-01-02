//! A stand-in for the GitLab REST v4 API (tests only; feature `standin` lets the server's
//! end-to-end suite start one): the routes the provider calls, in front of the conformance kit's
//! in-memory host. It is strict where the spec's promises live: a member below Maintainer cannot
//! add a hook or a deploy token, a deploy token records its project and scopes, and every hook
//! keeps what it was created with, so a test can assert them.
//!
//! Tests never call the real API (the live tier does, behind credentials).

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
use ever_one_vcs_api::conformance::model::{MemComment, MemPull, MemRepo, MemStatus, MemoryHost};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

/// A token of a Maintainer of every project.
pub const MAINTAINER: &str = "glpat-maintainer";
/// A token of a Developer: reads everything, may add neither hooks nor deploy tokens.
pub const DEVELOPER: &str = "glpat-developer";

/// A project hook as it was created.
#[derive(Debug, Clone)]
pub struct StandinHook {
    /// GitLab's id.
    pub id: i64,
    /// The project.
    pub project: u64,
    /// The body it was created (or last updated) with.
    pub body: Value,
}

/// A deploy token as it was created.
#[derive(Debug, Clone)]
pub struct StandinDeployToken {
    /// GitLab's id.
    pub id: i64,
    /// The project it opens.
    pub project: u64,
    /// Its scopes.
    pub scopes: Vec<String>,
    /// The user clones authenticate as.
    pub username: String,
    /// The token.
    pub token: String,
    /// Revoked?
    pub revoked: bool,
}

#[derive(Default)]
struct Extra {
    hooks: Vec<StandinHook>,
    deploy_tokens: Vec<StandinDeployToken>,
    users: BTreeMap<String, i64>,
    next: i64,
    /// The merge commit of each merged merge request, by (project id, iid).
    merges: BTreeMap<(u64, u64), String>,
    /// A commit someone else makes just before the next one is taken: branch, path, content.
    race: Option<(String, String, String)>,
}

/// The stand-in's state.
#[derive(Clone, Default)]
pub struct Standin {
    /// The repositories.
    pub host: MemoryHost,
    extra: Arc<Mutex<Extra>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    Maintainer,
    Developer,
    Anonymous,
}

fn status(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({ "message": message }))).into_response()
}

fn not_found() -> Response {
    status(StatusCode::NOT_FOUND, "404 Not Found")
}

fn forbidden() -> Response {
    status(StatusCode::FORBIDDEN, "403 Forbidden")
}

/// The login of the account a token belongs to.
const fn login(who: Caller) -> &'static str {
    match who {
        Caller::Maintainer => "gl-maintainer",
        Caller::Developer => "gl-developer",
        Caller::Anonymous => "anonymous",
    }
}

fn caller(headers: &HeaderMap) -> Result<Caller, Response> {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return Ok(Caller::Anonymous);
    };
    match value.strip_prefix("Bearer ").unwrap_or(value) {
        MAINTAINER => Ok(Caller::Maintainer),
        DEVELOPER => Ok(Caller::Developer),
        _ => Err(status(StatusCode::UNAUTHORIZED, "401 Unauthorized")),
    }
}

fn project_json(r: &MemRepo) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "path": r.name,
        "path_with_namespace": r.full_name(),
        "namespace": { "full_path": r.owner },
        "default_branch": r.default_branch,
        "visibility": if r.private { "private" } else { "public" },
        "web_url": format!("https://gitlab.example/{}", r.full_name()),
    })
}

fn commit_json(r: &MemRepo, sha: &str) -> Option<Value> {
    let c = r.commit(sha)?;
    Some(json!({
        "id": c.sha,
        "message": c.message,
        "author_name": c.author,
        "authored_date": c.at.format(&Rfc3339).unwrap_or_default(),
        "web_url": format!("https://gitlab.example/{}/-/commit/{}", r.full_name(), c.sha),
    }))
}

impl Standin {
    fn with<T>(&self, f: impl FnOnce(&mut Extra) -> T) -> T {
        f(&mut self.extra.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Every hook that exists now.
    #[must_use]
    pub fn hooks(&self) -> Vec<StandinHook> {
        self.with(|e| e.hooks.clone())
    }

    /// Every deploy token ever created.
    #[must_use]
    pub fn deploy_tokens(&self) -> Vec<StandinDeployToken> {
        self.with(|e| e.deploy_tokens.clone())
    }

    /// The notes written on merge requests, oldest first: (project id, iid, body).
    #[must_use]
    pub fn notes(&self) -> Vec<(u64, u64, String)> {
        self.host
            .repos()
            .iter()
            .flat_map(|r| {
                r.comments
                    .iter()
                    .map(|c| (r.id, c.number, c.body.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Someone else writes `content` to `path` on `branch` once the next commit has been asked for
    /// and before it is taken: a push between a caller's read and its write.
    pub fn race(&self, branch: &str, path: &str, content: &str) {
        self.with(|e| e.race = Some((branch.into(), path.into(), content.into())));
    }

    /// The id of the user `username`, made on first use.
    #[must_use]
    pub fn user(&self, username: &str) -> i64 {
        self.with(|e| {
            let next = 100 + i64::try_from(e.users.len()).unwrap_or(0);
            *e.users.entry(username.to_owned()).or_insert(next)
        })
    }

    /// A project by encoded path or id, when the caller may read it.
    fn project(&self, who: Caller, key: &str) -> Result<MemRepo, Response> {
        let repo = match key.parse::<u64>() {
            Ok(id) => self.host.repo_by_id(id),
            Err(_) => key
                .rsplit_once('/')
                .and_then(|(owner, name)| self.host.repo(owner, name)),
        }
        .ok_or_else(not_found)?;
        if repo.private && who == Caller::Anonymous {
            return Err(not_found());
        }
        Ok(repo)
    }
}

async fn user(headers: HeaderMap) -> Response {
    match caller(&headers) {
        Ok(Caller::Maintainer) => {
            Json(json!({ "id": 7, "username": "gl-maintainer" })).into_response()
        }
        Ok(Caller::Developer) => {
            Json(json!({ "id": 8, "username": "gl-developer" })).into_response()
        }
        Ok(Caller::Anonymous) => status(StatusCode::UNAUTHORIZED, "401 Unauthorized"),
        Err(refused) => refused,
    }
}

async fn users(
    State(s): State<Standin>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let found = query
        .get("username")
        .and_then(|name| s.with(|e| e.users.get(name).copied().map(|id| (id, name.clone()))));
    Json(match found {
        Some((id, name)) => json!([{ "id": id, "username": name }]),
        None => json!([]),
    })
    .into_response()
}

async fn projects(
    State(s): State<Standin>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let search = query.get("search").map(|q| q.to_lowercase());
    let list: Vec<Value> = s
        .host
        .repos()
        .iter()
        .filter(|r| who != Caller::Anonymous || !r.private)
        .filter(|r| {
            search
                .as_ref()
                .is_none_or(|q| r.name.to_lowercase().contains(q))
        })
        .map(project_json)
        .collect();
    Json(Value::Array(list)).into_response()
}

async fn project(
    State(s): State<Standin>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    match s.project(who, &key) {
        Ok(r) => Json(project_json(&r)).into_response(),
        Err(refused) => refused,
    }
}

fn named(list: &[(String, String)], name: Option<&str>) -> Response {
    let one = |(name, sha): &(String, String)| json!({ "name": name, "commit": { "id": sha } });
    match name {
        None => Json(Value::Array(list.iter().map(one).collect())).into_response(),
        Some(name) => match list.iter().rev().find(|(n, _)| n == name) {
            Some(found) => Json(one(found)).into_response(),
            None => not_found(),
        },
    }
}

fn tree(r: &MemRepo, query: &BTreeMap<String, String>) -> Response {
    let Some(entries) = query
        .get("ref")
        .and_then(|at| r.resolve(at))
        .and_then(|sha| r.tree(&sha))
    else {
        return not_found();
    };
    let under = query.get("path").map_or("", String::as_str);
    let recursive = query.get("recursive").is_some_and(|v| v == "true");
    let prefix = format!("{under}/");
    let per_page: usize = query
        .get("per_page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let page: usize = query.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let list: Vec<Value> = entries
        .iter()
        .filter(|e| {
            let rest = if under.is_empty() {
                Some(e.path.as_str())
            } else {
                e.path.strip_prefix(&prefix)
            };
            rest.is_some_and(|rest| recursive || !rest.contains('/'))
        })
        .skip(page.saturating_sub(1) * per_page)
        .take(per_page)
        .map(|e| {
            json!({
                "id": format!("{:040x}", e.path.len()),
                "name": e.path.rsplit('/').next().unwrap_or(&e.path),
                "type": if e.dir { "tree" } else { "blob" },
                "path": e.path,
                "mode": if e.dir { "040000" } else { "100644" },
            })
        })
        .collect();
    Json(Value::Array(list)).into_response()
}

/// The last commit up to `sha` that changed `path`.
fn last_commit_of(r: &MemRepo, sha: &str, path: &str) -> String {
    let content = |sha: &str| r.commit(sha).and_then(|c| c.files.get(path));
    let mut at = sha.to_owned();
    while let Some(parent) = r.commit(&at).and_then(|c| c.parent.clone()) {
        if content(&parent) != content(&at) {
            break;
        }
        at = parent;
    }
    at
}

fn file(r: &MemRepo, path: &str, query: &BTreeMap<String, String>) -> Response {
    let (path, raw) = match path.strip_suffix("/raw") {
        Some(path) => (path, true),
        None => (path, false),
    };
    let Some((sha, content)) = query
        .get("ref")
        .and_then(|at| r.resolve(at))
        .and_then(|sha| {
            r.blob(&sha, path)
                .map(str::to_owned)
                .map(|text| (sha, text))
        })
    else {
        return not_found();
    };
    let last = last_commit_of(r, &sha, path);
    if raw {
        return content.into_response();
    }
    (
        [
            ("x-gitlab-size", content.len().to_string()),
            ("x-gitlab-last-commit-id", last.clone()),
        ],
        Json(json!({
            "file_name": path.rsplit('/').next().unwrap_or(path),
            "file_path": path,
            "size": content.len(),
            "encoding": "base64",
            "content": STANDARD.encode(&content),
            "blob_id": format!("{:040x}", content.len()),
            "last_commit_id": last,
        })),
    )
        .into_response()
}

fn compare(r: &MemRepo, query: &BTreeMap<String, String>) -> Response {
    let Some(files) = query
        .get("from")
        .zip(query.get("to"))
        .and_then(|(from, to)| r.compare(from, to))
    else {
        return not_found();
    };
    let mut diffs = Vec::new();
    for p in &files.added {
        diffs.push(json!({ "new_path": p, "old_path": p, "new_file": true }));
    }
    for p in &files.modified {
        diffs.push(json!({ "new_path": p, "old_path": p }));
    }
    for p in &files.removed {
        diffs.push(json!({ "new_path": p, "old_path": p, "deleted_file": true }));
    }
    Json(json!({ "diffs": diffs })).into_response()
}

fn merge_request(s: &Standin, r: &MemRepo, iid: &str) -> Response {
    let Some(p) = iid.parse().ok().and_then(|n: u64| r.pulls.get(&n)) else {
        return not_found();
    };
    let source = if p.head_repo.eq_ignore_ascii_case(&r.full_name()) {
        r.id
    } else {
        p.head_repo
            .rsplit_once('/')
            .and_then(|(o, n)| s.host.repo(o, n))
            .map_or(999_999, |fork| fork.id)
    };
    Json(json!({
        "iid": p.number,
        "title": p.title,
        "state": if p.state == "open" { "opened" } else { p.state.as_str() },
        "sha": p.head_sha,
        "source_branch": p.head_ref,
        "target_branch": p.base_ref,
        "source_project_id": source,
        "target_project_id": r.id,
        "author": { "username": p.author },
        "draft": p.draft,
        "labels": p.labels,
        "merge_commit_sha": s.with(|e| e.merges.get(&(r.id, p.number)).cloned()),
        "web_url": format!("https://gitlab.example/{}/-/merge_requests/{}", r.full_name(), p.number),
    }))
    .into_response()
}

fn bad_request(message: &str) -> Response {
    status(StatusCode::BAD_REQUEST, message)
}

/// `POST repository/branches?branch=&ref=`.
fn new_branch(s: &Standin, r: &MemRepo, query: &BTreeMap<String, String>) -> Response {
    let (Some(name), Some(sha)) = (
        query.get("branch"),
        query.get("ref").and_then(|at| r.resolve(at)),
    ) else {
        return bad_request("Invalid reference name");
    };
    if r.branches.contains_key(name) {
        return bad_request("Branch already exists");
    }
    let _ = s.host.update(&r.owner, &r.name, |r| {
        r.branches.insert(name.clone(), sha.clone());
    });
    (
        StatusCode::CREATED,
        Json(json!({ "name": name, "commit": { "id": sha } })),
    )
        .into_response()
}

/// `POST repository/commits`: one commit on an existing branch, each action checked as GitLab
/// checks it (create a new path, update or delete an existing one, whose last commit is still the
/// action's `last_commit_id` when it names one). Only a Maintainer commits to the default branch,
/// as a protected branch allows.
fn new_commit(s: &Standin, who: Caller, r: &MemRepo, body: &Value) -> Response {
    let raced = s
        .with(|e| e.race.take())
        .and_then(|(branch, path, content)| {
            let changes = [(path.as_str(), Some(content.as_str()))];
            s.host
                .commit(&r.owner, &r.name, &branch, &changes, "someone else's")?;
            s.host.repo(&r.owner, &r.name)
        });
    let r = raced.as_ref().unwrap_or(r);
    let branch = body.get("branch").and_then(Value::as_str).unwrap_or("");
    let Some(head) = r.branches.get(branch) else {
        return bad_request("You can only create or edit files when you are on a branch");
    };
    if branch == r.default_branch && who != Caller::Maintainer {
        return forbidden();
    }
    let files = r.commit(head).map(|c| c.files.clone()).unwrap_or_default();
    let mut changes: Vec<(String, Option<String>)> = Vec::new();
    for a in body
        .get("actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let path = a.get("file_path").and_then(Value::as_str).unwrap_or("");
        let content = a.get("content").and_then(Value::as_str).map(str::to_owned);
        let known = a.get("last_commit_id").and_then(Value::as_str);
        if files.contains_key(path) && known.is_some_and(|k| k != last_commit_of(r, head, path)) {
            return bad_request(&format!(
                "The file has changed since you started editing it: {path}"
            ));
        }
        match (
            a.get("action").and_then(Value::as_str),
            files.contains_key(path),
        ) {
            (Some("create"), false) | (Some("update"), true) => {
                changes.push((path.to_owned(), content));
            }
            (Some("delete"), true) => changes.push((path.to_owned(), None)),
            (Some("create"), true) => return bad_request("A file with this name already exists"),
            (Some("update" | "delete"), false) => {
                return bad_request("A file with this name doesn't exist");
            }
            _ => return bad_request("actions[action] does not have a valid value"),
        }
    }
    let changes: Vec<(&str, Option<&str>)> = changes
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_deref()))
        .collect();
    let message = body
        .get("commit_message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(sha) = s.host.commit(&r.owner, &r.name, branch, &changes, message) else {
        return not_found();
    };
    let r = s.host.repo(&r.owner, &r.name).unwrap_or_else(|| r.clone());
    (
        StatusCode::CREATED,
        Json(commit_json(&r, &sha).unwrap_or(Value::Null)),
    )
        .into_response()
}

/// `POST merge_requests`: one open merge request per source branch.
fn new_merge_request(s: &Standin, r: &MemRepo, body: &Value) -> Response {
    let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let (head, base) = (field("source_branch"), field("target_branch"));
    let (Some(head_sha), true) = (
        r.branches.get(&head).cloned(),
        r.branches.contains_key(&base),
    ) else {
        return bad_request("Validation failed: the source or target branch does not exist");
    };
    if r.pulls
        .values()
        .any(|p| p.state == "open" && p.head_ref == head)
    {
        return status(
            StatusCode::CONFLICT,
            "Another open merge request already exists for this source branch",
        );
    }
    let number = r.pulls.keys().max().map_or(1, |n| n + 1);
    let pull = MemPull {
        number,
        title: field("title"),
        state: "open".into(),
        head_sha,
        head_ref: head,
        head_repo: r.full_name(),
        base_ref: base,
        author: "ever-one".into(),
        draft: false,
        labels: Vec::new(),
    };
    let _ = s
        .host
        .update(&r.owner, &r.name, |r| r.pulls.insert(number, pull));
    let r = s.host.repo(&r.owner, &r.name).unwrap_or_else(|| r.clone());
    let mut answer = merge_request(s, &r, &number.to_string());
    *answer.status_mut() = StatusCode::CREATED;
    answer
}

/// `PUT merge_requests/{iid}/merge`: a merge commit on the target with the source's files. Only
/// a Maintainer merges into the default branch, as a protected branch allows.
fn merge(s: &Standin, who: Caller, r: &MemRepo, iid: u64) -> Response {
    let Some(p) = r.pulls.get(&iid) else {
        return not_found();
    };
    if p.state != "open" {
        return status(StatusCode::METHOD_NOT_ALLOWED, "405 Method Not Allowed");
    }
    if p.base_ref == r.default_branch && who != Caller::Maintainer {
        return forbidden();
    }
    let head = r
        .branches
        .get(&p.head_ref)
        .cloned()
        .unwrap_or_else(|| p.head_sha.clone());
    let (Some(target), Some(source)) = (
        r.branches.get(&p.base_ref).and_then(|sha| r.commit(sha)),
        r.commit(&head),
    ) else {
        return status(StatusCode::NOT_ACCEPTABLE, "Branch cannot be merged");
    };
    // The target becomes the source's snapshot: every source file set, the rest removed.
    let mut changes: Vec<(&str, Option<&str>)> = source
        .files
        .iter()
        .map(|(path, content)| (path.as_str(), Some(content.as_str())))
        .collect();
    changes.extend(
        target
            .files
            .keys()
            .filter(|path| !source.files.contains_key(*path))
            .map(|path| (path.as_str(), None)),
    );
    let message = format!("Merge branch {} into {}", p.head_ref, p.base_ref);
    let Some(sha) = s
        .host
        .commit(&r.owner, &r.name, &p.base_ref, &changes, &message)
    else {
        return not_found();
    };
    let _ = s.host.update(&r.owner, &r.name, |r| {
        if let Some(p) = r.pulls.get_mut(&iid) {
            p.state = "merged".into();
        }
    });
    s.with(|e| e.merges.insert((r.id, iid), sha));
    let r = s.host.repo(&r.owner, &r.name).unwrap_or_else(|| r.clone());
    merge_request(s, &r, &iid.to_string())
}

/// `POST statuses/{sha}`: GitLab's state names, mapped to the contract's for the host model.
/// A commit GitLab does not have is a 404; the same state posted again for a context is the 400
/// GitLab answers ("Cannot transition status").
fn new_status(s: &Standin, r: &MemRepo, sha: &str, body: &Value) -> Response {
    let text = |k: &str| body.get(k).and_then(Value::as_str);
    let Some(commit) = r.commit(sha) else {
        return status(StatusCode::NOT_FOUND, "404 Commit Not Found");
    };
    let state = match text("state") {
        Some("pending" | "running") => "pending",
        Some("success") => "success",
        Some("failed") => "failure",
        Some("canceled") => "error",
        _ => return bad_request("state does not have a valid value"),
    };
    let Some(name) = text("name").filter(|n| !n.is_empty()) else {
        return bad_request("name is missing");
    };
    let sha = commit.sha.clone();
    if s.host
        .statuses(&r.owner, &r.name, &sha)
        .iter()
        .any(|old| old.context == name && old.state == state)
    {
        return bad_request(
            "Cannot transition status via :run from :running (Reason(s): Status cannot transition via \"run\")",
        );
    }
    let made = MemStatus {
        sha: sha.clone(),
        context: name.to_owned(),
        state: state.to_owned(),
        target_url: text("target_url").map(str::to_owned),
        description: text("description").unwrap_or("").to_owned(),
    };
    if !s.host.set_status(&r.owner, &r.name, made) {
        return not_found();
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "sha": sha,
            "name": name,
            "status": text("state"),
            "target_url": text("target_url"),
            "description": text("description"),
        })),
    )
        .into_response()
}

fn note_json(c: &MemComment) -> Value {
    json!({
        "id": c.id,
        "body": c.body,
        "system": false,
        "author": { "username": c.author },
    })
}

/// `GET merge_requests/{iid}/notes`, paged as GitLab pages them (newest first unless `sort=asc`).
fn list_notes(r: &MemRepo, iid: u64, query: &BTreeMap<String, String>) -> Response {
    let mut notes = r
        .comments
        .iter()
        .filter(|c| c.number == iid)
        .collect::<Vec<_>>();
    if query.get("sort").is_none_or(|v| v != "asc") {
        notes.reverse();
    }
    let per_page: usize = query
        .get("per_page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let page: usize = query.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let list: Vec<Value> = notes
        .into_iter()
        .skip(page.saturating_sub(1) * per_page)
        .take(per_page)
        .map(note_json)
        .collect();
    Json(Value::Array(list)).into_response()
}

/// `PUT merge_requests/{iid}`: only `state_event: close` changes anything here.
fn update_merge_request(s: &Standin, r: &MemRepo, iid: u64, body: &Value) -> Response {
    if body.get("state_event").and_then(Value::as_str) == Some("close") {
        let _ = s.host.update(&r.owner, &r.name, |r| {
            if let Some(p) = r.pulls.get_mut(&iid)
                && p.state == "open"
            {
                p.state = "closed".into();
            }
        });
    }
    let r = s.host.repo(&r.owner, &r.name).unwrap_or_else(|| r.clone());
    merge_request(s, &r, &iid.to_string())
}

/// The write routes the change operations call (spec 028 / H07); `None` when the request is
/// not one of them. Anonymous callers write nothing.
fn write(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    rest: &str,
    query: &BTreeMap<String, String>,
    body: &Value,
) -> Option<Response> {
    let iid = |tail: &str| {
        rest.strip_prefix("merge_requests/")
            .and_then(|x| x.strip_suffix(tail))
            .and_then(|n| n.parse::<u64>().ok())
            .filter(|n| r.pulls.contains_key(n))
    };
    let owned = match (method.as_str(), rest) {
        ("POST", "repository/branches" | "repository/commits" | "merge_requests") => true,
        ("POST", path) if path.starts_with("statuses/") => true,
        ("PUT" | "POST", path) => path.starts_with("merge_requests/"),
        _ => false,
    };
    if !owned {
        return None;
    }
    if who == Caller::Anonymous {
        return Some(status(StatusCode::UNAUTHORIZED, "401 Unauthorized"));
    }
    Some(match (method.as_str(), rest) {
        ("POST", "repository/branches") => new_branch(s, r, query),
        ("POST", "repository/commits") => new_commit(s, who, r, body),
        ("POST", "merge_requests") => new_merge_request(s, r, body),
        ("PUT", _) if rest.ends_with("/merge") => {
            iid("/merge").map_or_else(not_found, |n| merge(s, who, r, n))
        }
        ("POST", _) if rest.starts_with("statuses/") => {
            new_status(s, r, &rest["statuses/".len()..], body)
        }
        ("POST", _) if rest.ends_with("/notes") => match iid("/notes") {
            Some(n) => {
                let text = body.get("body").and_then(Value::as_str).unwrap_or("");
                match s.host.add_comment(&r.owner, &r.name, n, login(who), text) {
                    Some(id) => (
                        StatusCode::CREATED,
                        Json(json!({ "id": id, "body": text, "system": false })),
                    )
                        .into_response(),
                    None => not_found(),
                }
            }
            None => not_found(),
        },
        ("PUT", _) if rest.contains("/notes/") => edit_note(s, r, rest, body),
        ("PUT", _) => iid("").map_or_else(not_found, |n| update_merge_request(s, r, n, body)),
        _ => not_found(),
    })
}

/// `PUT merge_requests/{iid}/notes/{id}`: 404 for a note that is not on that merge request.
fn edit_note(s: &Standin, r: &MemRepo, rest: &str, body: &Value) -> Response {
    let ids = rest
        .strip_prefix("merge_requests/")
        .and_then(|x| x.split_once("/notes/"))
        .and_then(|(iid, id)| Some((iid.parse::<u64>().ok()?, id.parse::<u64>().ok()?)));
    let Some((_, id)) =
        ids.filter(|(iid, id)| r.comments.iter().any(|c| c.id == *id && c.number == *iid))
    else {
        return not_found();
    };
    let text = body.get("body").and_then(Value::as_str).unwrap_or("");
    s.host
        .edit_comment(&r.owner, &r.name, id, text)
        .map_or_else(not_found, |c| Json(note_json(&c)).into_response())
}

fn hooks(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    id: Option<&str>,
    body: &Value,
) -> Response {
    if who != Caller::Maintainer {
        return forbidden();
    }
    let id = id.and_then(|id| id.parse::<i64>().ok());
    s.with(|e| match (method.as_str(), id) {
        ("GET", None) => Json(Value::Array(
            e.hooks
                .iter()
                .filter(|h| h.project == r.id)
                .map(|h| json!({ "id": h.id, "url": h.body["url"] }))
                .collect(),
        ))
        .into_response(),
        ("POST", None) => {
            e.next += 1;
            let hook = StandinHook {
                id: e.next,
                project: r.id,
                body: body.clone(),
            };
            e.hooks.push(hook);
            (StatusCode::CREATED, Json(json!({ "id": e.next }))).into_response()
        }
        ("PUT", Some(id)) => match e.hooks.iter_mut().find(|h| h.id == id && h.project == r.id) {
            Some(hook) => {
                hook.body = body.clone();
                Json(json!({ "id": id })).into_response()
            }
            None => not_found(),
        },
        ("DELETE", Some(id)) => {
            let before = e.hooks.len();
            e.hooks.retain(|h| !(h.id == id && h.project == r.id));
            if e.hooks.len() == before {
                not_found()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
        _ => not_found(),
    })
}

fn deploy_tokens(
    s: &Standin,
    who: Caller,
    r: &MemRepo,
    method: &Method,
    id: Option<&str>,
    body: &Value,
) -> Response {
    if who != Caller::Maintainer {
        return forbidden();
    }
    let id = id.and_then(|id| id.parse::<i64>().ok());
    s.with(|e| match (method.as_str(), id) {
        ("POST", None) => {
            e.next += 1;
            let token = StandinDeployToken {
                id: e.next,
                project: r.id,
                scopes: body
                    .get("scopes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect(),
                username: format!("gitlab+deploy-token-{}", e.next),
                token: format!("gldt-{:08}", e.next),
                revoked: false,
            };
            let answer = json!({
                "id": token.id,
                "name": body.get("name"),
                "username": token.username,
                "token": token.token,
                "expires_at": body.get("expires_at"),
                "scopes": token.scopes,
            });
            e.deploy_tokens.push(token);
            (StatusCode::CREATED, Json(answer)).into_response()
        }
        ("DELETE", Some(id)) => {
            match e
                .deploy_tokens
                .iter_mut()
                .find(|t| t.id == id && t.project == r.id && !t.revoked)
            {
                Some(token) => {
                    token.revoked = true;
                    StatusCode::NO_CONTENT.into_response()
                }
                None => not_found(),
            }
        }
        _ => not_found(),
    })
}

async fn project_rest(
    State(s): State<Standin>,
    method: Method,
    Path((key, rest)): Path<(String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let who = match caller(&headers) {
        Ok(who) => who,
        Err(refused) => return refused,
    };
    let r = match s.project(who, &key) {
        Ok(r) => r,
        Err(refused) => return refused,
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let Some(answer) = write(&s, who, &r, &method, &rest, &query, &body) {
        return answer;
    }
    let after = |prefix: &str| -> Option<Option<&str>> {
        if rest == prefix {
            Some(None)
        } else {
            rest.strip_prefix(prefix)
                .and_then(|r| r.strip_prefix('/'))
                .map(Some)
        }
    };
    if let Some(name) = after("repository/branches") {
        let list: Vec<(String, String)> = r.branches.clone().into_iter().collect();
        return named(&list, name);
    }
    if let Some(name) = after("repository/tags") {
        return match name {
            // Newest first, as GitLab lists them.
            None => named(&r.tags.iter().rev().cloned().collect::<Vec<_>>(), None),
            Some(name) => named(&r.tags, Some(name)),
        };
    }
    if let Some(Some(sha)) = after("repository/commits") {
        return match r.resolve(sha).and_then(|sha| commit_json(&r, &sha)) {
            Some(v) => Json(v).into_response(),
            None => not_found(),
        };
    }
    if rest == "repository/tree" {
        return tree(&r, &query);
    }
    if let Some(Some(path)) = after("repository/files") {
        return file(&r, path, &query);
    }
    if rest == "repository/compare" {
        return compare(&r, &query);
    }
    if let Some(iid) = rest
        .strip_prefix("merge_requests/")
        .and_then(|x| x.strip_suffix("/notes"))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| r.pulls.contains_key(n))
        .filter(|_| method == Method::GET)
    {
        return list_notes(&r, iid, &query);
    }
    if let Some(Some(iid)) = after("merge_requests") {
        return merge_request(&s, &r, iid);
    }
    if let Some(Some(id)) = after("members/all") {
        let login = s.with(|e| {
            e.users
                .iter()
                .find(|(_, user)| user.to_string() == id)
                .map(|(name, _)| name.clone())
        });
        let level = login
            .and_then(|login| r.permissions.get(&login).cloned())
            .and_then(|p| match p.as_str() {
                "admin" => Some(40),
                "write" => Some(30),
                "read" => Some(20),
                _ => None,
            });
        return match level {
            Some(level) => Json(json!({ "access_level": level })).into_response(),
            None => not_found(),
        };
    }
    if let Some(id) = after("hooks") {
        return hooks(&s, who, &r, &method, id, &body);
    }
    if let Some(id) = after("deploy_tokens") {
        return deploy_tokens(&s, who, &r, &method, id, &body);
    }
    not_found()
}

/// The stand-in's routes (under `/api/v4`, as the provider calls them).
pub fn router(s: Standin) -> Router {
    Router::new()
        .route("/api/v4/user", get(user))
        .route("/api/v4/users", get(users))
        .route("/api/v4/projects", get(projects))
        .route("/api/v4/projects/{key}", get(project))
        .route("/api/v4/projects/{key}/{*rest}", any(project_rest))
        .with_state(s)
}

/// Starts a stand-in on a loopback port; its base URL and state.
///
/// # Errors
/// When no loopback port can be bound.
pub async fn serve() -> std::io::Result<(String, Standin)> {
    let standin = Standin::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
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
    use ever_one_vcs_api::conformance::ScriptedHost;
    use ever_one_vcs_api::{Credential, RepoRef, SourceCx, VcsProvider};

    use super::{MAINTAINER, Standin};

    /// The group every scripted project lives in (a nested one: GitLab namespaces nest).
    pub(crate) const GROUP: &str = "acme/platform";

    /// The real provider in front of a running stand-in: a `vcs-conformance` host.
    pub(crate) struct GitLabHost {
        pub(crate) standin: Standin,
        pub(crate) gitlab: crate::GitLab,
        pub(crate) base: String,
        token: String,
        workspace: WorkspaceId,
    }

    impl GitLabHost {
        pub(crate) async fn start() -> Self {
            let (base, standin) = super::serve().await.expect("a loopback port");
            Self {
                gitlab: crate::GitLab::for_standin(&base),
                standin,
                base,
                token: MAINTAINER.into(),
                workspace: WorkspaceId::new(),
            }
        }

        pub(crate) fn with_token(mut self, token: &str) -> Self {
            token.clone_into(&mut self.token);
            self
        }
    }

    #[async_trait]
    impl ScriptedHost for GitLabHost {
        fn provider(&self) -> Arc<dyn VcsProvider> {
            Arc::new(self.gitlab.clone())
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
            SourceCx::new(self.workspace, "con_standin", credential)
        }

        async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
            let repo = self.standin.host.create(GROUP, name, files);
            Ok(RepoRef {
                host: "gitlab".into(),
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
                .ok_or_else(|| "no such project".to_owned())
        }

        async fn open_pull(&self, repo: &RepoRef, head: &str) -> Result<u64, String> {
            self.standin
                .host
                .open_pull(&repo.owner, &repo.repo, head, "main", "mallory")
                .ok_or_else(|| format!("no branch `{head}` to open a merge request from"))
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

        async fn tag(&self, repo: &RepoRef, name: &str, sha: &str) -> Result<(), String> {
            if self.standin.host.tag(&repo.owner, &repo.repo, name, sha) {
                Ok(())
            } else {
                Err("no such commit".to_owned())
            }
        }
    }
}

// A-H08-2: the kit against the stand-in; spec 028: the change a `GitOps` target proposes.
#[cfg(test)]
ever_one_vcs_api::vcs_conformance!(async { Some(host::GitLabHost::start().await) });
#[cfg(test)]
ever_one_vcs_api::vcs_conformance_changes!(async { Some(host::GitLabHost::start().await) });
// Spec 033 / H12: commit statuses and the one comment a pull request carries.
#[cfg(test)]
ever_one_vcs_api::vcs_conformance_feedback!(async { Some(host::GitLabHost::start().await) });

#[cfg(test)]
mod tests {
    use super::host::{GROUP, GitLabHost};
    use super::{DEVELOPER, STANDARD};
    use base64::Engine as _;
    use ever_one_core::OneError;
    use ever_one_vcs_api::conformance::ScriptedHost as _;
    use ever_one_vcs_api::conformance::model::MemPull;
    use ever_one_vcs_api::{
        CloneAuth, Credential, HookEvent, HookSpec, RepoPermission, VcsProvider as _,
    };

    /// GitLab answers 400 "Cannot transition status" when a context is posted in the state it is
    /// already in; the provider takes that as done. The unknown commit is still an error.
    #[tokio::test]
    async fn the_same_state_twice_is_not_an_error() {
        use ever_one_vcs_api::{CommitState, CommitStatus};

        let host = GitLabHost::start().await;
        let repo = host.create_repo("twice", &[("a", "a")]).await.unwrap();
        let p = host.provider();
        let sha = p
            .resolve_ref(&host.cx(), &repo, "main")
            .await
            .unwrap()
            .unwrap();
        let status = CommitStatus {
            context: "ever/preview/twice".into(),
            state: CommitState::Error,
            target_url: None,
            description: "x".into(),
        };
        p.set_commit_status(&host.cx(), &repo, &sha, &status)
            .await
            .unwrap();
        p.set_commit_status(&host.cx(), &repo, &sha, &status)
            .await
            .unwrap();
        // GitLab has no error state: an error is posted as `failed` and reads back as a failure.
        let seen = host.statuses(&repo, &sha).await.unwrap();
        assert_eq!(
            seen,
            [("ever/preview/twice".to_owned(), "failure".into(), None)]
        );
        let unknown = p
            .set_commit_status(&host.cx(), &repo, &"0".repeat(40), &status)
            .await;
        assert!(matches!(unknown, Err(OneError::NotFound(_))), "{unknown:?}");
    }

    fn basic_of(auth: &CloneAuth) -> (String, String) {
        let CloneAuth::Header { value, .. } = auth else {
            panic!("not a header: {auth:?}");
        };
        let decoded = STANDARD
            .decode(value.strip_prefix("Basic ").unwrap())
            .unwrap();
        let text = String::from_utf8(decoded).unwrap();
        let (user, secret) = text.split_once(':').unwrap();
        (user.to_owned(), secret.to_owned())
    }

    /// Spec 028: a proposal on GitLab is one commit whose actions create, update and delete;
    /// closing notes first; a Developer's token proposes but GitLab will not let it merge into
    /// the protected default branch (a conflict-free refusal: forbidden); a connection without a
    /// credential writes nothing. Known-good control: the Maintainer's merge of the same request.
    #[tokio::test]
    async fn a_developer_proposes_and_only_a_maintainer_merges() {
        use ever_one_vcs_api::FileChange;

        let maintainer = GitLabHost::start().await;
        let repo = maintainer
            .create_repo(
                "deploy",
                &[("web.yaml", "replicas: 1\n"), ("old.yaml", "x\n")],
            )
            .await
            .unwrap();
        let as_who = |credential| {
            ever_one_vcs_api::SourceCx::new(
                ever_one_core::WorkspaceId::new(),
                "con_dev",
                credential,
            )
        };
        let p = maintainer.provider();
        let cx = as_who(Credential::Token {
            value: DEVELOPER.into(),
            refresh: None,
            expires_at: None,
            user: None,
        });
        let main = p.resolve_ref(&cx, &repo, "main").await.unwrap().unwrap();
        p.create_branch(&cx, &repo, "ever-one/r1", &main)
            .await
            .unwrap();
        let files = [
            FileChange {
                path: "web.yaml".into(),
                content: Some("replicas: 2\n".into()),
            },
            FileChange {
                path: "new.yaml".into(),
                content: Some("n\n".into()),
            },
            FileChange {
                path: "old.yaml".into(),
                content: None,
            },
        ];
        let head = p
            .commit_files(&cx, &repo, "ever-one/r1", &main, &files, "r1")
            .await
            .unwrap();
        let commits = maintainer
            .standin
            .host
            .repo(GROUP, "deploy")
            .unwrap()
            .commits;
        assert_eq!(commits.len(), 2, "one commit for three files");
        assert_eq!(commits[1].sha, head);
        assert_eq!(commits[1].parent.as_deref(), Some(main.as_str()));

        let first = p
            .open_change_request(&cx, &repo, "ever-one/r1", "main", "r1", "web: 2")
            .await
            .unwrap();
        assert!(first.url.ends_with("/-/merge_requests/1"), "{}", first.url);
        let refused = p.merge_change_request(&cx, &repo, first.number).await;
        assert!(
            matches!(refused, Err(OneError::Forbidden(_))),
            "{refused:?}"
        );
        p.close_change_request(&cx, &repo, first.number, "superseded by !2")
            .await
            .unwrap();
        assert_eq!(
            maintainer
                .standin
                .notes()
                .into_iter()
                .map(|(_, n, body)| (n, body))
                .collect::<Vec<_>>(),
            [(1, "superseded by !2".to_owned())]
        );

        let second = p
            .open_change_request(&cx, &repo, "ever-one/r1", "main", "r1", "web: 2")
            .await
            .unwrap();
        let merged = p
            .merge_change_request(&maintainer.cx(), &repo, second.number)
            .await
            .unwrap();
        assert_eq!(
            p.resolve_ref(&maintainer.cx(), &repo, "main")
                .await
                .unwrap()
                .as_deref(),
            Some(merged.as_str())
        );

        let none = p
            .create_branch(&as_who(Credential::None), &repo, "ever-one/r2", &main)
            .await;
        assert!(matches!(none, Err(OneError::Forbidden(_))), "{none:?}");
    }

    /// A push between the read of the branch and the commit: a file it changed is not written
    /// over, and a file it did not touch is written on top of it.
    #[tokio::test]
    async fn a_file_someone_else_changed_meanwhile_is_not_written_over() {
        use ever_one_vcs_api::FileChange;

        let host = GitLabHost::start().await;
        let p = host.provider();
        let files = [("app.yml", "name: shop\n"), ("notes.txt", "n\n")];
        for (name, theirs, content, taken) in [
            ("same", "app.yml", Some("name: mine\n"), false),
            ("taken-out", "app.yml", None, false),
            ("other", "notes.txt", Some("name: mine\n"), true),
        ] {
            let repo = host.create_repo(name, &files).await.unwrap();
            let main = p
                .resolve_ref(&host.cx(), &repo, "main")
                .await
                .unwrap()
                .unwrap();
            host.standin.race("main", theirs, "name: theirs\n");
            let change = FileChange {
                path: "app.yml".into(),
                content: content.map(str::to_owned),
            };
            let done = p
                .commit_files(&host.cx(), &repo, "main", &main, &[change], "mine")
                .await;
            let at = host.standin.host.repo(GROUP, name).unwrap();
            let now = at.commit(&at.branches["main"]).unwrap();
            assert_eq!(now.files[theirs], "name: theirs\n", "{name}: {done:?}");
            if taken {
                assert_eq!(now.sha, done.unwrap());
                assert_eq!(now.files["app.yml"], "name: mine\n");
            } else {
                assert!(matches!(done, Err(OneError::Conflict(_))), "{done:?}");
                assert_eq!(at.commits.len(), 2, "theirs only");
            }
        }
    }

    /// Decision 8 and A-H08-6: a deploy token is `read_repository` for that one project; clones
    /// use it and say they are narrowed. Without Maintainer the creation is refused, and the
    /// clone falls back to the connection's token and says so (the known-good control of the
    /// narrowed lease). `internal_url` is where builders clone from.
    #[tokio::test]
    async fn deploy_tokens_clone_one_project_and_the_fallback_says_so() {
        let host = GitLabHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let mut cx = host.cx();
        let made = host
            .gitlab
            .provision_clone_token(&cx, &shop, "ever-one res_x")
            .await
            .unwrap()
            .unwrap();
        let tokens = host.standin.deploy_tokens();
        let stored = tokens.last().unwrap();
        assert_eq!(stored.scopes, ["read_repository"]);
        assert_eq!(
            stored.project,
            host.standin.host.repo(GROUP, "shop").unwrap().id
        );
        assert_eq!(
            made.external_id.as_deref(),
            Some(stored.id.to_string().as_str())
        );
        assert!(made.expires_at.is_some());
        assert!(
            !format!("{made:?}").contains(&stored.token),
            "no secret printed"
        );

        cx.repo_credential = Some(made.credential.clone());
        cx.internal_url = Some("https://gitlab.internal:8443/".into());
        let lease = host
            .gitlab
            .clone_credential(&cx, &shop, time::Duration::hours(2))
            .await
            .unwrap();
        assert!(lease.narrowed && lease.read_only);
        assert_eq!(lease.repository, "acme/platform/shop");
        assert_eq!(
            lease.url,
            "https://gitlab.internal:8443/acme/platform/shop.git"
        );
        assert_eq!(
            basic_of(&lease.auth),
            (stored.username.clone(), stored.token.clone())
        );

        // Control: without the deploy token the same connection clones as itself.
        let fallback = host
            .gitlab
            .clone_credential(&host.cx(), &shop, time::Duration::hours(2))
            .await
            .unwrap();
        assert!(!fallback.narrowed);
        assert_eq!(basic_of(&fallback.auth).0, "oauth2");
        assert!(fallback.url.starts_with(&host.base));

        // A member below Maintainer cannot create one.
        let developer = GitLabHost::start().await.with_token(DEVELOPER);
        let repo = developer
            .create_repo("api", &[("a.txt", "a")])
            .await
            .unwrap();
        let refused = developer
            .gitlab
            .provision_clone_token(&developer.cx(), &repo, "ever-one res_y")
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");
        assert!(developer.standin.deploy_tokens().is_empty());

        host.gitlab
            .revoke_clone_token(&host.cx(), &shop, &stored.id.to_string())
            .await
            .unwrap();
        assert!(host.standin.deploy_tokens().last().unwrap().revoked);
    }

    /// Decision 8: the hook is created once with One's own secret and the three event kinds, and
    /// updated in place; without Maintainer it is refused.
    #[tokio::test]
    async fn hooks_are_installed_once_with_our_secret() {
        let host = GitLabHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let spec = |secret: &str, events: &[HookEvent]| HookSpec {
            id: "hk_01J9W6ZZZZZZZZZZZZZZZZZZZZ".into(),
            secret: secret.into(),
            events: events.to_vec(),
        };
        let all = [HookEvent::Push, HookEvent::Tag, HookEvent::PullRequest];
        let installed = host
            .gitlab
            .install_webhook(&host.cx(), &shop, &spec("s3cret-one", &all))
            .await
            .unwrap();
        assert!(
            installed
                .url
                .ends_with("/v1/hooks/gitlab/hk_01J9W6ZZZZZZZZZZZZZZZZZZZZ"),
            "{}",
            installed.url
        );
        let hooks = host.standin.hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].body["token"], "s3cret-one");
        assert_eq!(hooks[0].body["push_events"], true);
        assert_eq!(hooks[0].body["tag_push_events"], true);
        assert_eq!(hooks[0].body["merge_requests_events"], true);
        // Again (a rotated secret, fewer events): the same hook, updated.
        let again = host
            .gitlab
            .install_webhook(&host.cx(), &shop, &spec("s3cret-two", &[HookEvent::Push]))
            .await
            .unwrap();
        assert_eq!(again.external_id, installed.external_id);
        let hooks = host.standin.hooks();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].body["token"], "s3cret-two");
        assert_eq!(hooks[0].body["tag_push_events"], false);
        assert!(!format!("{:?}", spec("s3cret-one", &all)).contains("s3cret"));

        let developer = GitLabHost::start().await.with_token(DEVELOPER);
        let repo = developer
            .create_repo("api", &[("a.txt", "a")])
            .await
            .unwrap();
        let refused = developer
            .gitlab
            .install_webhook(&developer.cx(), &repo, &spec("x", &all))
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");

        host.gitlab
            .remove_webhook(&host.cx(), &shop, &installed)
            .await
            .unwrap();
        assert!(host.standin.hooks().is_empty());
        // Already gone counts as removed.
        host.gitlab
            .remove_webhook(&host.cx(), &shop, &installed)
            .await
            .unwrap();
    }

    /// Decision 22 and A-H08-12: merge requests and the author's access level, read through the
    /// connection.
    #[tokio::test]
    async fn merge_requests_and_permissions_read_through_the_connection() {
        let host = GitLabHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let head = host
            .commit(&shop, "feature/cart", &[("c.txt", Some("c"))], "cart")
            .await
            .unwrap();
        let fork = host
            .standin
            .host
            .create("mallory", "shop", &[("a.txt", "a")]);
        let pull = |number, head_repo: &str, state: &str| MemPull {
            number,
            title: "Cart".into(),
            state: state.into(),
            head_sha: head.clone(),
            head_ref: "feature/cart".into(),
            head_repo: head_repo.into(),
            base_ref: "main".into(),
            author: "mallory".into(),
            draft: true,
            labels: vec!["preview".into()],
        };
        host.standin.host.update(GROUP, "shop", |r| {
            r.pulls.insert(7, pull(7, "acme/platform/shop", "open"));
            r.pulls.insert(8, pull(8, &fork.full_name(), "merged"));
            r.permissions.insert("ada".into(), "admin".into());
            r.permissions.insert("grace".into(), "write".into());
            r.permissions.insert("mallory".into(), "read".into());
        });
        for login in ["ada", "grace", "mallory", "stranger"] {
            let _ = host.standin.user(login);
        }
        let cx = host.cx();
        let same = host
            .gitlab
            .pull_request(&cx, &shop, 7)
            .await
            .unwrap()
            .unwrap();
        assert!(!same.from_fork && same.draft);
        assert_eq!(same.state, "open");
        assert_eq!(same.head_repo, "acme/platform/shop");
        assert_eq!(same.labels, ["preview"]);
        assert_eq!(same.author_login, "mallory");
        let forked = host
            .gitlab
            .pull_request(&cx, &shop, 8)
            .await
            .unwrap()
            .unwrap();
        assert!(forked.from_fork);
        assert_eq!(
            (forked.state.as_str(), forked.head_repo.as_str()),
            ("merged", "mallory/shop")
        );
        assert!(
            host.gitlab
                .pull_request(&cx, &shop, 9)
                .await
                .unwrap()
                .is_none()
        );
        for (login, want) in [
            ("ada", RepoPermission::Admin),
            ("grace", RepoPermission::Write),
            ("mallory", RepoPermission::Read),
            ("stranger", RepoPermission::None),
            ("nobody-at-all", RepoPermission::None),
        ] {
            assert_eq!(
                host.gitlab
                    .author_permission(&cx, &shop, login)
                    .await
                    .unwrap(),
                want,
                "{login}"
            );
        }
    }

    /// A-H08-16 (GitLab): a public project reads without a credential; a private one is not
    /// found; another instance's address is refused before any call.
    #[tokio::test]
    async fn public_projects_read_without_a_credential() {
        let host = GitLabHost::start().await.with_token("");
        let open = host.create_repo("open", &[("a.txt", "a")]).await.unwrap();
        let closed = host.create_repo("closed", &[("b.txt", "b")]).await.unwrap();
        host.standin
            .host
            .update(GROUP, "open", |r| r.private = false);
        let cx = host.cx();
        assert_eq!(cx.credential, Credential::None);
        assert!(
            host.gitlab
                .resolve_ref(&cx, &open, "main")
                .await
                .unwrap()
                .is_some()
        );
        assert!(host.gitlab.repo_info(&cx, &closed).await.unwrap().is_none());
        assert!(
            host.gitlab
                .source_repos(&cx, None, 1)
                .await
                .unwrap()
                .is_empty()
        );
        let lease = host
            .gitlab
            .clone_credential(&cx, &open, time::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(lease.auth, CloneAuth::None);
        let mut elsewhere = host.cx();
        elsewhere.base_url = Some("https://gitlab.other.example".into());
        let refused = host.gitlab.repo_info(&elsewhere, &open).await.unwrap_err();
        assert!(matches!(refused, OneError::Invalid(_)), "{refused}");
    }
}
