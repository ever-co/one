//! A stand-in for the GitHub REST API (test-only): the routes the connection plane calls, in
//! front of the conformance kit's in-memory host. It is strict where the spec's promises live: an
//! installation token reads only the repositories it was minted for, a token without
//! `pull_requests` cannot read pull requests, and every mint is logged with the repositories and
//! permissions asked for, so a test can assert what a clone token was narrowed to (A-H08-6).
//!
//! Tests never call the real API (the live tier does, behind credentials).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::WorkspaceId;
use ever_one_vcs_api::conformance::ScriptedHost;
use ever_one_vcs_api::conformance::model::{
    MemComment, MemCommit, MemPull, MemRepo, MemStatus, MemoryHost,
};
use ever_one_vcs_api::{Credential, RepoRef, SourceCx, VcsProvider};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

/// The account the stand-in's installation belongs to.
pub(crate) const ACCOUNT: &str = "acme";
/// The installation.
pub(crate) const INSTALLATION: &str = "42";
/// A personal token that reads everything on the host.
pub(crate) const PAT: &str = "ghp_standin";

/// One minted installation token and what it was narrowed to.
#[derive(Debug, Clone)]
pub(crate) struct Minted {
    pub(crate) token: String,
    pub(crate) repositories: Option<Vec<String>>,
    pub(crate) permissions: Value,
}

/// The stand-in's state.
#[derive(Clone, Default)]
pub(crate) struct Standin {
    pub(crate) host: MemoryHost,
    minted: Arc<Mutex<Vec<Minted>>>,
    revoked: Arc<AtomicBool>,
    /// Trees written through the Git Data API, by id: a whole snapshot each.
    trees: Arc<Mutex<BTreeMap<String, BTreeMap<String, String>>>>,
    /// The merge commit of each merged pull request, by (repository id, number).
    merges: Arc<Mutex<BTreeMap<(u64, u64), String>>>,
}

enum Caller {
    App,
    Installation(Minted),
    Person,
    Anonymous,
}

fn status(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({ "message": message }))).into_response()
}

fn not_found() -> Response {
    status(StatusCode::NOT_FOUND, "Not Found")
}

impl Standin {
    /// Every token minted so far, oldest first.
    pub(crate) fn minted(&self) -> Vec<Minted> {
        self.minted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Suspends the installation: no token is minted any more.
    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
    }

    fn caller(&self, headers: &HeaderMap) -> Result<Caller, Response> {
        let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
            return Ok(Caller::Anonymous);
        };
        let bearer = value.strip_prefix("Bearer ").unwrap_or(value);
        if bearer == PAT {
            return Ok(Caller::Person);
        }
        if bearer.starts_with("ghs_") {
            return self
                .minted()
                .into_iter()
                .find(|m| m.token == bearer)
                .map(Caller::Installation)
                .ok_or_else(|| status(StatusCode::UNAUTHORIZED, "Bad credentials"));
        }
        if bearer.split('.').count() == 3 {
            return Ok(Caller::App);
        }
        Err(status(StatusCode::UNAUTHORIZED, "Bad credentials"))
    }

    /// The repository, when the caller may read it (GitHub answers 404 otherwise).
    fn readable(&self, caller: &Caller, owner: &str, name: &str) -> Result<MemRepo, Response> {
        let repo = self.host.repo(owner, name).ok_or_else(not_found)?;
        let allowed = !repo.private
            || match caller {
                Caller::Person => true,
                Caller::Installation(m) => {
                    repo.owner.eq_ignore_ascii_case(ACCOUNT)
                        && m.repositories.as_ref().is_none_or(|names| {
                            names.iter().any(|n| n.eq_ignore_ascii_case(&repo.name))
                        })
                }
                Caller::App | Caller::Anonymous => false,
            };
        if allowed { Ok(repo) } else { Err(not_found()) }
    }

    /// The repository, when the caller may write `what` (`contents` or `pull_requests`) in it:
    /// a person's token, or an installation token minted with that permission as `write`.
    fn writable(
        &self,
        caller: &Caller,
        owner: &str,
        name: &str,
        what: &str,
    ) -> Result<MemRepo, Response> {
        let repo = match caller {
            // Anyone may read a public repository; writing needs a grant.
            Caller::App | Caller::Anonymous => return Err(not_found()),
            _ => self.readable(caller, owner, name)?,
        };
        if let Caller::Installation(m) = caller
            && m.permissions.get(what).and_then(Value::as_str) != Some("write")
        {
            return Err(status(
                StatusCode::FORBIDDEN,
                "Resource not accessible by integration",
            ));
        }
        Ok(repo)
    }

    /// The comments written on pull requests, as (repository id, number, body), oldest first
    /// within a repository.
    pub(crate) fn comments(&self) -> Vec<(u64, u64, String)> {
        self.host
            .repos()
            .into_iter()
            .flat_map(|r| {
                r.comments
                    .into_iter()
                    .map(|c| (r.id, c.number, c.body))
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// A 40-hex id for an object the stand-in writes.
fn object_id(seed: &str) -> String {
    use std::fmt::Write as _;
    use std::hash::{Hash as _, Hasher as _};
    let mut out = String::new();
    for round in 0u8..3 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (round, seed).hash(&mut h);
        let _ = write!(out, "{:016x}", h.finish());
    }
    out.truncate(40);
    out
}

/// Whether `ancestor` is `sha` or one of its parents' ancestors.
fn descends(r: &MemRepo, sha: &str, ancestor: &str) -> bool {
    let mut at = Some(sha.to_owned());
    while let Some(sha) = at {
        if sha == ancestor {
            return true;
        }
        at = r.commit(&sha).and_then(|c| c.parent.clone());
    }
    false
}

fn repo_json(r: &MemRepo) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "full_name": r.full_name(),
        "owner": { "login": r.owner },
        "private": r.private,
        "default_branch": r.default_branch,
        "html_url": format!("https://github.example/{}", r.full_name()),
    })
}

async fn mint(
    State(s): State<Standin>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    match s.caller(&headers) {
        Ok(Caller::App) => {}
        Ok(_) => return status(StatusCode::UNAUTHORIZED, "A JSON web token is required"),
        Err(refused) => return refused,
    }
    if s.revoked.load(Ordering::SeqCst) {
        return status(
            StatusCode::FORBIDDEN,
            "This installation has been suspended",
        );
    }
    if id != INSTALLATION {
        return not_found();
    }
    let repositories: Option<Vec<String>> = body.get("repositories").and_then(|r| {
        r.as_array().map(|list| {
            list.iter()
                .filter_map(|n| n.as_str().map(str::to_owned))
                .collect()
        })
    });
    if let Some(names) = &repositories
        && let Some(missing) = names.iter().find(|n| s.host.repo(ACCOUNT, n).is_none())
    {
        return status(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!(
                "There is at least one repository that does not exist or is not accessible to the parent installation: {missing}"
            ),
        );
    }
    let mut minted = s.minted.lock().unwrap_or_else(PoisonError::into_inner);
    let token = format!("ghs_{:04}", minted.len() + 1);
    minted.push(Minted {
        token: token.clone(),
        repositories,
        permissions: body.get("permissions").cloned().unwrap_or(Value::Null),
    });
    let expires = (OffsetDateTime::now_utc() + Duration::hours(1))
        .format(&Rfc3339)
        .unwrap_or_default();
    (
        StatusCode::CREATED,
        Json(json!({ "token": token, "expires_at": expires })),
    )
        .into_response()
}

/// `GET /app/installations/{id}`: one of the App's installations (an App's JWT only).
async fn installation(
    State(s): State<Standin>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match s.caller(&headers) {
        Ok(Caller::App) => {}
        Ok(_) => return status(StatusCode::UNAUTHORIZED, "A JSON web token is required"),
        Err(refused) => return refused,
    }
    if id != INSTALLATION {
        return not_found();
    }
    Json(json!({ "id": 42, "account": { "login": ACCOUNT } })).into_response()
}

async fn installation_repos(State(s): State<Standin>, headers: HeaderMap) -> Response {
    let caller = match s.caller(&headers) {
        Ok(Caller::Installation(m)) => Caller::Installation(m),
        Ok(_) => return status(StatusCode::FORBIDDEN, "an installation token is required"),
        Err(refused) => return refused,
    };
    let repos: Vec<Value> = s
        .host
        .repos()
        .iter()
        .filter(|r| s.readable(&caller, &r.owner, &r.name).is_ok())
        .map(repo_json)
        .collect();
    Json(json!({ "total_count": repos.len(), "repositories": repos })).into_response()
}

async fn user_repos(State(s): State<Standin>, headers: HeaderMap) -> Response {
    match s.caller(&headers) {
        Ok(Caller::Person) => {}
        Ok(_) => return status(StatusCode::UNAUTHORIZED, "Requires authentication"),
        Err(refused) => return refused,
    }
    Json(Value::Array(s.host.repos().iter().map(repo_json).collect())).into_response()
}

async fn repo(
    State(s): State<Standin>,
    Path((owner, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let caller = match s.caller(&headers) {
        Ok(c) => c,
        Err(refused) => return refused,
    };
    match s.readable(&caller, &owner, &name) {
        Ok(r) => Json(repo_json(&r)).into_response(),
        Err(refused) => refused,
    }
}

fn commit_json(r: &MemRepo, sha: &str) -> Option<Value> {
    let c = r.commit(sha)?;
    Some(json!({
        "sha": c.sha,
        "html_url": format!("https://github.example/{}/commit/{}", r.full_name(), c.sha),
        "commit": {
            "message": c.message,
            "author": { "name": c.author, "date": c.at.format(&Rfc3339).unwrap_or_default() },
        },
    }))
}

fn pull_json(s: &Standin, r: &MemRepo, number: u64) -> Option<Value> {
    let p = r.pulls.get(&number)?;
    let head_id = if p.head_repo.eq_ignore_ascii_case(&r.full_name()) {
        Some(r.id)
    } else {
        p.head_repo
            .split_once('/')
            .and_then(|(o, n)| s.host.repo(o, n))
            .map(|h| h.id)
    };
    let head_repo = head_id.map(|id| json!({ "id": id, "full_name": p.head_repo }));
    Some(json!({
        "number": p.number,
        "title": p.title,
        "state": if p.state == "open" { "open" } else { "closed" },
        "merged": p.state == "merged",
        "draft": p.draft,
        "user": { "login": p.author },
        "labels": p.labels.iter().map(|l| json!({ "name": l })).collect::<Vec<_>>(),
        "head": { "sha": p.head_sha, "ref": p.head_ref, "repo": head_repo },
        "base": { "ref": p.base_ref, "repo": { "id": r.id, "full_name": r.full_name() } },
        "merge_commit_sha": s.merges.lock().unwrap_or_else(PoisonError::into_inner).get(&(r.id, number)),
        "html_url": format!("https://github.example/{}/pull/{}", r.full_name(), p.number),
    }))
}

#[allow(
    clippy::too_many_lines,
    reason = "one arm per route under a repository; splitting them would hide the table"
)]
async fn repo_rest(
    State(s): State<Standin>,
    Path((owner, name, rest)): Path<(String, String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let caller = match s.caller(&headers) {
        Ok(c) => c,
        Err(refused) => return refused,
    };
    let r = match s.readable(&caller, &owner, &name) {
        Ok(r) => r,
        Err(refused) => return refused,
    };
    let refs = |list: Vec<(String, String)>| {
        Json(Value::Array(
            list.into_iter()
                .map(|(name, sha)| json!({ "name": name, "commit": { "sha": sha } }))
                .collect(),
        ))
        .into_response()
    };
    if rest == "branches" {
        return refs(r.branches.clone().into_iter().collect());
    }
    if rest == "tags" {
        return refs(r.tags.iter().rev().cloned().collect());
    }
    if let Some(spelled) = rest.strip_prefix("commits/") {
        let git_ref = match spelled.split_once('/') {
            Some(("heads", branch)) => format!("refs/heads/{branch}"),
            Some(("tags", tag)) => format!("refs/tags/{tag}"),
            _ => spelled.to_owned(),
        };
        return match r.resolve(&git_ref).and_then(|sha| commit_json(&r, &sha)) {
            Some(v) => Json(v).into_response(),
            None => status(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("No commit found for SHA: {spelled}"),
            ),
        };
    }
    if let Some(branch) = rest.strip_prefix("git/ref/heads/") {
        return match r.branches.get(branch) {
            Some(sha) => Json(json!({
                "ref": format!("refs/heads/{branch}"),
                "object": { "sha": sha, "type": "commit" },
            }))
            .into_response(),
            None => not_found(),
        };
    }
    if let Some(sha) = rest.strip_prefix("git/commits/") {
        let Some(c) = r.commit(sha) else {
            return not_found();
        };
        // A commit's tree is its snapshot, kept so a tree can be written on top of it.
        let tree = format!("tree{}", &c.sha[..36.min(c.sha.len())]);
        s.trees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tree.clone(), c.files.clone());
        return Json(json!({
            "sha": c.sha,
            "message": c.message,
            "tree": { "sha": tree },
            "parents": c.parent.iter().map(|p| json!({ "sha": p })).collect::<Vec<_>>(),
        }))
        .into_response();
    }
    if let Some(sha) = rest.strip_prefix("git/trees/") {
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
        return Json(json!({ "sha": sha, "tree": entries, "truncated": false })).into_response();
    }
    if let Some(path) = rest.strip_prefix("contents/") {
        let Some(sha) = query.get("ref").and_then(|at| r.resolve(at)) else {
            return not_found();
        };
        return match r.blob(&sha, path) {
            Some(content) => Json(json!({
                "type": "file",
                "path": path,
                "size": content.len(),
                "encoding": "base64",
                "content": format!("{}\n", STANDARD.encode(content)),
            }))
            .into_response(),
            None if r
                .tree(&sha)
                .is_some_and(|t| t.iter().any(|e| e.dir && e.path == path)) =>
            {
                Json(json!([])).into_response()
            }
            None => not_found(),
        };
    }
    if let Some(range) = rest.strip_prefix("compare/") {
        let Some(files) = range
            .split_once("...")
            .and_then(|(base, head)| r.compare(base, head))
        else {
            return not_found();
        };
        let listed = |paths: &[String], status: &str| -> Vec<Value> {
            paths
                .iter()
                .map(|p| json!({ "filename": p, "status": status }))
                .collect()
        };
        let mut out = listed(&files.added, "added");
        out.extend(listed(&files.modified, "modified"));
        out.extend(listed(&files.removed, "removed"));
        return Json(json!({ "files": out })).into_response();
    }
    if let Some(found) = feedback_read(&caller, &r, &rest, &query) {
        return found;
    }
    if let Some(number) = rest.strip_prefix("pulls/") {
        if let Caller::Installation(m) = &caller
            && m.permissions.get("pull_requests").is_none()
        {
            return status(
                StatusCode::FORBIDDEN,
                "Resource not accessible by integration",
            );
        }
        return match number.parse().ok().and_then(|n| pull_json(&s, &r, n)) {
            Some(v) => Json(v).into_response(),
            None => not_found(),
        };
    }
    if let Some(login) = rest
        .strip_prefix("collaborators/")
        .and_then(|l| l.strip_suffix("/permission"))
    {
        let permission = r.permissions.get(login).map_or("none", String::as_str);
        return Json(json!({ "permission": permission, "user": { "login": login } }))
            .into_response();
    }
    not_found()
}

fn created(v: Value) -> Response {
    (StatusCode::CREATED, Json(v)).into_response()
}

fn unprocessable(message: &str) -> Response {
    status(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// `POST git/refs`: a new branch at a commit the repository has.
fn new_branch(s: &Standin, r: &MemRepo, body: &Value) -> Response {
    let (Some(name), Some(sha)) = (
        body.get("ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("refs/heads/")),
        body.get("sha").and_then(Value::as_str),
    ) else {
        return unprocessable("Reference name and sha are required");
    };
    if r.commit(sha).is_none() {
        return unprocessable("Object does not exist");
    }
    if r.branches.contains_key(name) {
        return unprocessable("Reference already exists");
    }
    let _ = s.host.update(&r.owner, &r.name, |r| {
        r.branches.insert(name.to_owned(), sha.to_owned());
    });
    created(json!({ "ref": format!("refs/heads/{name}"), "object": { "sha": sha } }))
}

/// `POST git/trees`: a snapshot on a base tree (or a commit's), with paths set or removed.
fn new_tree(s: &Standin, r: &MemRepo, body: &Value) -> Response {
    let mut trees = s.trees.lock().unwrap_or_else(PoisonError::into_inner);
    let base = body.get("base_tree").and_then(Value::as_str).unwrap_or("");
    let Some(mut files) = trees
        .get(base)
        .cloned()
        .or_else(|| r.commit(base).map(|c| c.files.clone()))
    else {
        return unprocessable("base_tree is not a valid tree");
    };
    for entry in body
        .get("tree")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            return unprocessable("tree.path is required");
        };
        match (
            entry.get("content").and_then(Value::as_str),
            entry.get("sha"),
        ) {
            (Some(content), _) => {
                files.insert(path.to_owned(), content.to_owned());
            }
            (None, Some(Value::Null)) => {
                if files.remove(path).is_none() {
                    return unprocessable(&format!("tree.path {path} does not exist"));
                }
            }
            _ => return unprocessable("tree entries need content or a null sha"),
        }
    }
    let id = object_id(&format!("tree:{files:?}"));
    trees.insert(id.clone(), files);
    created(json!({ "sha": id }))
}

/// `POST git/commits`: a commit with one parent and a written tree; no branch moves.
fn new_commit(s: &Standin, r: &MemRepo, body: &Value) -> Response {
    let tree = body.get("tree").and_then(Value::as_str).unwrap_or("");
    let Some(files) = s
        .trees
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(tree)
        .cloned()
    else {
        return unprocessable("Tree SHA does not exist");
    };
    let parents: Vec<String> = body
        .get("parents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .collect();
    if parents.len() != 1 || r.commit(&parents[0]).is_none() {
        return unprocessable("Parent SHA does not exist");
    }
    let message = body.get("message").and_then(Value::as_str).unwrap_or("");
    let sha = object_id(&format!("{}:{}:{message}:{files:?}", r.id, r.commits.len()));
    let commit = MemCommit {
        sha: sha.clone(),
        parent: Some(parents[0].clone()),
        message: message.to_owned(),
        author: "Ever One".into(),
        at: OffsetDateTime::now_utc(),
        files,
    };
    let _ = s.host.update(&r.owner, &r.name, |r| r.commits.push(commit));
    created(json!({ "sha": sha, "tree": { "sha": tree } }))
}

/// `PATCH git/refs/heads/{branch}`: moves a branch, only forward unless forced.
fn move_branch(s: &Standin, r: &MemRepo, branch: &str, body: &Value) -> Response {
    let Some(current) = r.branches.get(branch) else {
        return unprocessable("Reference does not exist");
    };
    let Some(sha) = body.get("sha").and_then(Value::as_str) else {
        return unprocessable("sha is required");
    };
    if r.commit(sha).is_none() {
        return unprocessable("Object does not exist");
    }
    let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
    if !force && !descends(r, sha, current) {
        return unprocessable("Update is not a fast forward");
    }
    let _ = s.host.update(&r.owner, &r.name, |r| {
        r.branches.insert(branch.to_owned(), sha.to_owned());
    });
    Json(json!({ "ref": format!("refs/heads/{branch}"), "object": { "sha": sha } })).into_response()
}

/// `POST pulls`: one open pull request per head branch.
fn new_pull(s: &Standin, r: &MemRepo, body: &Value) -> Response {
    let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let (head, base) = (field("head"), field("base"));
    let (Some(head_sha), true) = (
        r.branches.get(&head).cloned(),
        r.branches.contains_key(&base),
    ) else {
        return unprocessable("Validation Failed: head or base is not a branch");
    };
    if r.pulls
        .values()
        .any(|p| p.state == "open" && p.head_ref == head)
    {
        return unprocessable(&format!(
            "A pull request already exists for {}:{head}.",
            r.owner
        ));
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
        author: "ever-one[bot]".into(),
        draft: false,
        labels: Vec::new(),
    };
    let _ = s
        .host
        .update(&r.owner, &r.name, |r| r.pulls.insert(number, pull));
    created(json!({
        "number": number,
        "html_url": format!("https://github.example/{}/pull/{number}", r.full_name()),
    }))
}

/// `PUT pulls/{n}/merge`: a merge commit on the base with the head's files.
fn merge_pull(s: &Standin, r: &MemRepo, number: u64) -> Response {
    let Some(p) = r.pulls.get(&number) else {
        return not_found();
    };
    let head = r
        .branches
        .get(&p.head_ref)
        .cloned()
        .unwrap_or_else(|| p.head_sha.clone());
    let (Some(base_sha), Some(files)) = (
        r.branches.get(&p.base_ref).cloned(),
        r.commit(&head).map(|c| c.files.clone()),
    ) else {
        return status(
            StatusCode::METHOD_NOT_ALLOWED,
            "Pull Request is not mergeable",
        );
    };
    if p.state != "open" {
        return status(
            StatusCode::METHOD_NOT_ALLOWED,
            "Pull Request is not mergeable",
        );
    }
    let message = format!(
        "Merge pull request #{number} from {}/{}",
        r.owner, p.head_ref
    );
    let sha = object_id(&format!("{}:{}:{message}", r.id, r.commits.len()));
    let base_ref = p.base_ref.clone();
    let commit = MemCommit {
        sha: sha.clone(),
        parent: Some(base_sha),
        message,
        author: "Ever One".into(),
        at: OffsetDateTime::now_utc(),
        files,
    };
    let _ = s.host.update(&r.owner, &r.name, |r| {
        r.commits.push(commit);
        r.branches.insert(base_ref, sha.clone());
        if let Some(p) = r.pulls.get_mut(&number) {
            p.state = "merged".into();
        }
    });
    s.merges
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((r.id, number), sha.clone());
    Json(json!({ "sha": sha, "merged": true, "message": "Pull Request successfully merged" }))
        .into_response()
}

/// The account a write is made as.
fn author(caller: &Caller) -> String {
    match caller {
        Caller::Person => "ada".into(),
        _ => format!("{ACCOUNT}-ever-one[bot]"),
    }
}

fn comment_json(r: &MemRepo, c: &MemComment) -> Value {
    json!({
        "id": c.id,
        "body": c.body,
        "user": { "login": c.author },
        "issue_url": format!("https://api.github.example/repos/{}/issues/{}", r.full_name(), c.number),
    })
}

/// The read routes of the feedback: a pull request's comments, one comment, a commit's
/// deployments. `None` when the path is none of them. An installation token needs the permission
/// it was minted for.
fn feedback_read(
    caller: &Caller,
    r: &MemRepo,
    rest: &str,
    query: &BTreeMap<String, String>,
) -> Option<Response> {
    let wants = if rest.starts_with("deployments") {
        "deployments"
    } else if rest.starts_with("issues/") {
        "pull_requests"
    } else {
        return None;
    };
    if let Caller::Installation(m) = caller
        && m.permissions.get(wants).is_none()
    {
        return Some(status(
            StatusCode::FORBIDDEN,
            "Resource not accessible by integration",
        ));
    }
    if rest == "deployments" {
        // Newest first, as GitHub lists them.
        let list: Vec<Value> = r
            .deployments
            .iter()
            .rev()
            .filter(|d| query.get("sha").is_none_or(|v| *v == d.sha))
            .filter(|d| query.get("environment").is_none_or(|v| *v == d.environment))
            .map(|d| json!({ "id": d.id, "sha": d.sha, "environment": d.environment }))
            .collect();
        return Some(Json(Value::Array(list)).into_response());
    }
    if let Some(id) = rest.strip_prefix("issues/comments/") {
        return Some(
            match id
                .parse::<u64>()
                .ok()
                .and_then(|id| r.comments.iter().find(|c| c.id == id))
            {
                Some(c) => Json(comment_json(r, c)).into_response(),
                None => not_found(),
            },
        );
    }
    let number = rest
        .strip_prefix("issues/")
        .and_then(|n| n.strip_suffix("/comments"))
        .and_then(|n| n.parse::<u64>().ok())
        .filter(|n| r.pulls.contains_key(n));
    let Some(number) = number else {
        return Some(not_found());
    };
    let per_page = query
        .get("per_page")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(30)
        .clamp(1, 100);
    let page = query
        .get("page")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1);
    let list: Vec<Value> = r
        .comments
        .iter()
        .filter(|c| c.number == number)
        .skip((page - 1) * per_page)
        .take(per_page)
        .map(|c| comment_json(r, c))
        .collect();
    Some(Json(Value::Array(list)).into_response())
}

/// `POST statuses/{sha}`: a status on a commit the repository has (else 422, as GitHub answers).
fn new_status(s: &Standin, r: &MemRepo, sha: &str, body: &Value) -> Response {
    let field = |k: &str| body.get(k).and_then(Value::as_str);
    let Some(state) =
        field("state").filter(|v| ["pending", "success", "failure", "error"].contains(v))
    else {
        return unprocessable("Validation Failed: state is invalid");
    };
    let description = field("description").unwrap_or("");
    if description.chars().count() > 140 {
        return unprocessable("Validation Failed: description is too long (maximum is 140)");
    }
    let context = field("context").unwrap_or("default");
    let status = MemStatus {
        sha: sha.to_owned(),
        context: context.to_owned(),
        state: state.to_owned(),
        target_url: field("target_url").map(str::to_owned),
        description: description.to_owned(),
    };
    if s.host.set_status(&r.owner, &r.name, status) {
        created(json!({ "state": state, "context": context }))
    } else {
        unprocessable(&format!("No commit found for SHA: {sha}"))
    }
}

/// `POST deployments`: a deployment of a ref the repository has (a commit), else 422.
fn new_deployment(s: &Standin, r: &MemRepo, body: &Value) -> Response {
    let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("");
    match s
        .host
        .create_deployment(&r.owner, &r.name, field("ref"), field("environment"))
    {
        Some(id) => {
            created(json!({ "id": id, "sha": field("ref"), "environment": field("environment") }))
        }
        None => unprocessable(&format!("No ref found for: {}", field("ref"))),
    }
}

/// `POST deployments/{id}/statuses`.
fn new_deployment_status(s: &Standin, r: &MemRepo, id: u64, body: &Value) -> Response {
    let state = body.get("state").and_then(Value::as_str).unwrap_or("");
    if ![
        "error",
        "failure",
        "inactive",
        "in_progress",
        "queued",
        "pending",
        "success",
    ]
    .contains(&state)
    {
        return unprocessable("Validation Failed: state is invalid");
    }
    let url = body.get("environment_url").and_then(Value::as_str);
    if s.host.deployment_status(&r.owner, &r.name, id, state, url) {
        created(json!({ "state": state, "environment_url": url }))
    } else {
        not_found()
    }
}

/// The write routes under a repository: the Git Data API (branches, trees, commits) and pull
/// requests. Writing needs `contents: write` or `pull_requests: write` (an installation's token)
/// or a person's token.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per write route under a repository; splitting them would hide the table"
)]
async fn repo_write(
    State(s): State<Standin>,
    Path((owner, name, rest)): Path<(String, String, String)>,
    method: axum::http::Method,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let caller = match s.caller(&headers) {
        Ok(c) => c,
        Err(refused) => return refused,
    };
    let what = if rest.starts_with("git/") {
        "contents"
    } else if rest.starts_with("statuses/") {
        "statuses"
    } else if rest.starts_with("deployments") {
        "deployments"
    } else {
        "pull_requests"
    };
    let r = match s.writable(&caller, &owner, &name, what) {
        Ok(r) => r,
        Err(refused) => return refused,
    };
    let pull = |n: &str| n.parse::<u64>().ok().filter(|n| r.pulls.contains_key(n));
    match (method.as_str(), rest.as_str()) {
        ("POST", "git/refs") => new_branch(&s, &r, &body),
        ("POST", "git/trees") => new_tree(&s, &r, &body),
        ("POST", "git/commits") => new_commit(&s, &r, &body),
        ("PATCH", path) if path.starts_with("git/refs/heads/") => {
            move_branch(&s, &r, path.trim_start_matches("git/refs/heads/"), &body)
        }
        ("POST", "pulls") => new_pull(&s, &r, &body),
        ("PATCH", path) if path.starts_with("pulls/") => {
            let Some(n) = path.strip_prefix("pulls/").and_then(pull) else {
                return not_found();
            };
            if body.get("state").and_then(Value::as_str) == Some("closed") {
                let _ = s.host.update(&r.owner, &r.name, |r| {
                    if let Some(p) = r.pulls.get_mut(&n)
                        && p.state == "open"
                    {
                        p.state = "closed".into();
                    }
                });
            }
            let r = s.host.repo(&owner, &name).unwrap_or(r);
            pull_json(&s, &r, n).map_or_else(not_found, |v| Json(v).into_response())
        }
        ("PUT", path) if path.starts_with("pulls/") => {
            match path
                .strip_prefix("pulls/")
                .and_then(|n| n.strip_suffix("/merge"))
                .and_then(pull)
            {
                Some(n) => merge_pull(&s, &r, n),
                None => not_found(),
            }
        }
        ("POST", path) if path.starts_with("statuses/") => {
            new_status(&s, &r, path.trim_start_matches("statuses/"), &body)
        }
        ("POST", "deployments") => new_deployment(&s, &r, &body),
        ("POST", path) if path.starts_with("deployments/") => {
            match path
                .strip_prefix("deployments/")
                .and_then(|n| n.strip_suffix("/statuses"))
                .and_then(|n| n.parse::<u64>().ok())
            {
                Some(id) => new_deployment_status(&s, &r, id, &body),
                None => not_found(),
            }
        }
        ("PATCH", path) if path.starts_with("issues/comments/") => {
            let id = path
                .trim_start_matches("issues/comments/")
                .parse::<u64>()
                .ok();
            let text = body.get("body").and_then(Value::as_str).unwrap_or("");
            match id.and_then(|id| s.host.edit_comment(&r.owner, &r.name, id, text)) {
                Some(c) => Json(comment_json(&r, &c)).into_response(),
                None => not_found(),
            }
        }
        ("POST", path) if path.starts_with("issues/") => {
            let Some(n) = path
                .strip_prefix("issues/")
                .and_then(|n| n.strip_suffix("/comments"))
                .and_then(pull)
            else {
                return not_found();
            };
            let text = body
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            match s
                .host
                .add_comment(&r.owner, &r.name, n, &author(&caller), &text)
            {
                Some(id) => {
                    let r = s.host.repo(&owner, &name).unwrap_or(r);
                    let c = r.comments.iter().find(|c| c.id == id).cloned();
                    c.map_or_else(not_found, |c| created(comment_json(&r, &c)))
                }
                None => not_found(),
            }
        }
        _ => not_found(),
    }
}

/// The stand-in's routes.
/// The code the stand-in converts (any other is refused, as a spent or unknown code is).
pub(crate) const MANIFEST_CODE: &str = "manifest-code-1";

/// `POST /app-manifests/{code}/conversions`: the App GitHub created from the manifest.
async fn convert(axum::extract::Path(code): axum::extract::Path<String>) -> Response {
    if code != MANIFEST_CODE {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "Not Found" })),
        )
            .into_response();
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "id": 987_654,
            "slug": "acme-ever-one",
            "name": "Acme Ever One",
            "owner": { "login": "acme" },
            "html_url": "https://github.example/apps/acme-ever-one",
            "client_id": "Iv1.standin",
            "client_secret": "standin-client-secret",
            "webhook_secret": "standin-webhook-secret",
            "pem": "-----BEGIN RSA PRIVATE KEY-----\nstandin\n-----END RSA PRIVATE KEY-----\n",
        })),
    )
        .into_response()
}

pub(crate) fn router(s: Standin) -> Router {
    Router::new()
        .route("/app-manifests/{code}/conversions", post(convert))
        .route("/app/installations/{id}", get(installation))
        .route("/app/installations/{id}/access_tokens", post(mint))
        .route("/installation/repositories", get(installation_repos))
        .route("/user/repos", get(user_repos))
        .route("/repos/{owner}/{repo}", get(repo))
        .route(
            "/repos/{owner}/{repo}/{*rest}",
            get(repo_rest)
                .post(repo_write)
                .patch(repo_write)
                .put(repo_write),
        )
        .with_state(s)
}

/// One RSA key per test process for the stand-in App (2048-bit generation is paid once).
fn app_key() -> String {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        use aws_lc_rs::encoding::AsDer as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048)
            .expect("an RSA key");
        let der = pair.as_der().expect("the key as DER");
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            STANDARD.encode(der.as_ref())
        )
    })
    .clone()
}

/// The real provider in front of a running stand-in: a `vcs-conformance` host.
pub(crate) struct GitHubHost {
    pub(crate) standin: Standin,
    pub(crate) github: crate::GitHub,
    pub(crate) base: String,
    credential: Credential,
    workspace: WorkspaceId,
}

impl GitHubHost {
    /// Starts a stand-in on a loopback port; the connection is the installation.
    pub(crate) async fn start() -> Self {
        let standin = Standin::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let base = format!("http://{}", listener.local_addr().expect("its address"));
        let app = router(standin.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            github: crate::GitHub::for_standin(&base, app_key()),
            standin,
            base,
            credential: Credential::Installation {
                id: INSTALLATION.into(),
            },
            workspace: WorkspaceId::new(),
        }
    }

    /// The same host through another credential.
    pub(crate) fn with(mut self, credential: Credential) -> Self {
        self.credential = credential;
        self
    }

    /// The stand-in's personal token as a connection credential.
    pub(crate) fn token() -> Credential {
        Credential::Token {
            value: PAT.into(),
            refresh: None,
            expires_at: None,
            user: None,
        }
    }
}

#[async_trait]
impl ScriptedHost for GitHubHost {
    fn provider(&self) -> Arc<dyn VcsProvider> {
        Arc::new(self.github.clone())
    }

    fn cx(&self) -> SourceCx {
        SourceCx::new(self.workspace, "con_standin", self.credential.clone())
    }

    async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
        let repo = self.standin.host.create(ACCOUNT, name, files);
        Ok(RepoRef {
            host: "github".into(),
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
            .ok_or_else(|| "no such repository or branch".to_owned())
    }

    async fn statuses(
        &self,
        repo: &RepoRef,
        sha: &str,
    ) -> Result<Vec<(String, String, Option<String>)>, String> {
        // GitHub's states are the contract's own: nothing to convert back.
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

// A-H08-2: the kit against the stand-in, as an installation and as a personal token; spec 028: the
// change a `GitOps` target proposes, both ways too.
ever_one_vcs_api::vcs_conformance!(async { Some(GitHubHost::start().await) });
ever_one_vcs_api::vcs_conformance_changes!(async { Some(GitHubHost::start().await) });
ever_one_vcs_api::vcs_conformance_feedback!(async { Some(GitHubHost::start().await) });

mod as_a_token {
    use super::GitHubHost;

    ever_one_vcs_api::vcs_conformance!(async {
        Some(GitHubHost::start().await.with(GitHubHost::token()))
    });
    ever_one_vcs_api::vcs_conformance_changes!(async {
        Some(GitHubHost::start().await.with(GitHubHost::token()))
    });
    ever_one_vcs_api::vcs_conformance_feedback!(async {
        Some(GitHubHost::start().await.with(GitHubHost::token()))
    });
}

mod tests {
    use ever_one_core::OneError;
    use ever_one_vcs_api::conformance::ScriptedHost as _;
    use ever_one_vcs_api::conformance::model::MemPull;
    use ever_one_vcs_api::{
        CloneAuth, Credential, RepoPermission, RepoRef, SourceCx, VcsProvider as _,
    };
    use serde_json::json;

    use super::{ACCOUNT, GitHubHost, STANDARD};
    use base64::Engine as _;

    fn secret_of(auth: &CloneAuth) -> String {
        let CloneAuth::Header { value, .. } = auth else {
            panic!("not a header: {auth:?}");
        };
        let decoded = STANDARD
            .decode(value.strip_prefix("Basic ").unwrap())
            .unwrap();
        String::from_utf8(decoded)
            .unwrap()
            .split_once(':')
            .unwrap()
            .1
            .to_owned()
    }

    async fn status_with(host: &GitHubHost, token: &str, path: &str) -> u16 {
        reqwest::Client::new()
            .get(format!("{}{path}", host.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    /// Spec 028: an installation proposes a change with a token minted for the one repository
    /// with `contents: write` and `pull_requests: write` (never the read token, which GitHub would
    /// refuse); closing comments first; a connection without a credential writes nothing.
    /// Known-good control: the read token minted for the same repository stays read-only.
    #[tokio::test]
    async fn changes_are_written_with_a_token_for_the_one_repository() {
        use ever_one_vcs_api::FileChange;

        let host = GitHubHost::start().await;
        let repo = host
            .create_repo("deploy", &[("web.yaml", "replicas: 1\n")])
            .await
            .unwrap();
        host.create_repo("other", &[("x", "x")]).await.unwrap();
        let p = host.provider();
        let cx = host.cx();
        let main = p.resolve_ref(&cx, &repo, "main").await.unwrap().unwrap();
        p.create_branch(&cx, &repo, "ever-one/r1", &main)
            .await
            .unwrap();
        let files = [FileChange {
            path: "web.yaml".into(),
            content: Some("replicas: 2\n".into()),
        }];
        p.commit_files(&cx, &repo, "ever-one/r1", &main, &files, "r1")
            .await
            .unwrap();
        let opened = p
            .open_change_request(&cx, &repo, "ever-one/r1", "main", "r1", "web: 2")
            .await
            .unwrap();
        assert!(opened.url.ends_with("/pull/1"), "{}", opened.url);
        p.close_change_request(&cx, &repo, opened.number, "superseded by #2")
            .await
            .unwrap();
        assert_eq!(
            host.standin
                .comments()
                .into_iter()
                .map(|(_, n, body)| (n, body))
                .collect::<Vec<_>>(),
            [(1, "superseded by #2".to_owned())]
        );

        let minted = host.standin.minted();
        let writes: Vec<_> = minted
            .iter()
            .filter(|m| m.permissions["contents"] == "write")
            .collect();
        assert_eq!(writes.len(), 1, "one write token, cached: {minted:?}");
        assert_eq!(
            writes[0].repositories.as_deref(),
            Some(&["deploy".to_owned()][..])
        );
        assert_eq!(writes[0].permissions["pull_requests"], "write");
        let read = minted
            .iter()
            .find(|m| m.permissions["contents"] == "read")
            .expect("the resolve read with a read token");
        assert_eq!(
            status_with(&host, &read.token, &format!("/repos/{ACCOUNT}/deploy")).await,
            200
        );
        let refused = reqwest::Client::new()
            .post(format!("{}/repos/{ACCOUNT}/deploy/git/refs", host.base))
            .bearer_auth(&read.token)
            .json(&json!({ "ref": "refs/heads/x", "sha": main }))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status().as_u16(), 403, "a read token cannot write");

        let anonymous = SourceCx::new(
            ever_one_core::WorkspaceId::new(),
            "con_none",
            Credential::None,
        );
        let none = p
            .create_branch(&anonymous, &repo, "ever-one/r2", &main)
            .await;
        assert!(matches!(none, Err(OneError::Forbidden(_))), "{none:?}");
    }

    /// Decision 7: a connection through an installation of the workspace's own App is
    /// proved by that App (`<happ>:<id>`), and every read and clone goes through that App's API
    /// with its key, cloning from its web address. Known-good control: the platform's App here
    /// answers nowhere, so the same connection without the App fails.
    #[tokio::test]
    async fn a_workspace_apps_installation_is_read_through_that_app() {
        use ever_one_vcs_api::AppKey;

        let host = GitHubHost::start().await;
        host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let platform = crate::GitHub::for_standin("http://127.0.0.1:9", super::app_key());
        let mut cx = SourceCx::new(
            ever_one_core::WorkspaceId::new(),
            "con_app",
            Credential::Installation {
                id: super::INSTALLATION.into(),
            },
        );
        cx.app = Some(AppKey {
            id: "happ_1".into(),
            app_id: "77".into(),
            private_key: super::app_key(),
            api_base: host.base.clone(),
            web_base: "https://ghes.example".into(),
        });
        let proof = platform
            .verify_link(ever_one_core::AccountId::new(), &cx)
            .await
            .unwrap();
        assert_eq!(proof.external_ref.as_deref(), Some("happ_1:42"));
        assert!(proof.label.starts_with(ACCOUNT), "{}", proof.label);
        let mut other = cx.clone();
        other.credential = Credential::Installation { id: "43".into() };
        assert!(matches!(
            platform
                .verify_link(ever_one_core::AccountId::new(), &other)
                .await
                .unwrap_err(),
            OneError::Forbidden(_)
        ));

        let repos = platform.source_repos(&cx, None, 1).await.unwrap();
        assert!(repos.iter().any(|r| r.name == "shop"), "{repos:?}");
        let shop = RepoRef {
            host: "github".into(),
            owner: ACCOUNT.into(),
            repo: "shop".into(),
        };
        let lease = platform
            .clone_credential(&cx, &shop, time::Duration::minutes(10))
            .await
            .unwrap();
        assert_eq!(lease.url, "https://ghes.example/acme/shop.git");
        assert!(secret_of(&lease.auth).starts_with("ghs_"));

        let mut without = cx.clone();
        without.app = None;
        assert!(platform.source_repos(&without, None, 1).await.is_err());
    }

    /// Decision 7: a workspace App's manifest asks for the platform App's permissions and
    /// events, points its webhook and redirect at the platform, and is posted to the person's
    /// account or an organization, on github.com or a GitHub Enterprise Server (its API at
    /// `/api/v3`); the code converts once into the App's identity and secrets.
    #[tokio::test]
    async fn a_workspace_app_is_made_from_a_manifest() {
        use ever_one_vcs_api::AppManifestRequest;

        let host = GitHubHost::start().await;
        let request = |web: Option<&str>, org: Option<&str>| AppManifestRequest {
            name: "Acme Ever One".into(),
            web_base: web.map(str::to_owned),
            organization: org.map(str::to_owned),
            hook_url: "https://one.example/v1/hooks/github/happ_1".into(),
            redirect_url: "https://one.example/v1/sources/apps/callback".into(),
            public_url: "https://one.example".into(),
            state: "st-1".into(),
        };
        let form = host
            .github
            .app_manifest(&request(None, None))
            .unwrap()
            .unwrap();
        assert_eq!(
            form.post_url,
            "https://github.com/settings/apps/new?state=st-1"
        );
        assert_eq!(form.api_base, "https://api.github.com");
        assert_eq!(
            form.manifest["hook_attributes"]["url"],
            "https://one.example/v1/hooks/github/happ_1"
        );
        assert_eq!(
            form.manifest["redirect_url"],
            "https://one.example/v1/sources/apps/callback"
        );
        assert_eq!(form.manifest["public"], false);
        assert_eq!(form.manifest["default_permissions"]["contents"], "write");
        assert_eq!(form.manifest["default_permissions"]["statuses"], "write");
        assert_eq!(form.manifest["default_permissions"]["deployments"], "write");
        assert!(
            form.manifest["default_events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e == "push")
        );
        let ghes = host
            .github
            .app_manifest(&request(Some("https://git.acme.dev/"), Some("platform")))
            .unwrap()
            .unwrap();
        assert_eq!(
            ghes.post_url,
            "https://git.acme.dev/organizations/platform/settings/apps/new?state=st-1"
        );
        assert_eq!(ghes.api_base, "https://git.acme.dev/api/v3");
        assert!(
            host.github
                .app_manifest(&request(Some("ftp://git.acme.dev"), None))
                .is_err()
        );

        let made = host
            .github
            .convert_app_manifest(&host.base, super::MANIFEST_CODE)
            .await
            .unwrap();
        assert_eq!(made.app_id, "987654");
        assert_eq!(made.slug, "acme-ever-one");
        assert_eq!(made.owner.as_deref(), Some("acme"));
        assert_eq!(made.webhook_secret, "standin-webhook-secret");
        assert!(made.private_key.contains("PRIVATE KEY"));
        assert!(
            !format!("{made:?}").contains("standin-"),
            "no secret printed"
        );
        let spent = host
            .github
            .convert_app_manifest(&host.base, "manifest-code-2")
            .await
            .unwrap_err();
        assert!(matches!(spent, OneError::Forbidden(_)), "{spent}");
    }

    /// Decision 7: a workspace App's webhook is verified with that App's own secret
    /// through the hooks registry; an unknown App and a wrong signature answer alike (400).
    /// Known-good control: the right signature passes verification (the stand-in has no
    /// database, so the dispatch after it fails: 500, never 400).
    #[tokio::test]
    async fn a_workspace_apps_webhook_is_verified_with_its_own_secret() {
        use axum::body::Bytes;
        use axum::extract::{Path, State};
        use axum::http::{HeaderMap, StatusCode};
        use ever_one_vcs_api::{HookRegistry, InstalledHook};

        struct Registry;
        #[async_trait::async_trait]
        impl HookRegistry for Registry {
            async fn find(&self, host: &str, id: &str) -> Result<Option<InstalledHook>, OneError> {
                Ok((host == "github" && id == "happ_1").then(|| InstalledHook {
                    workspace: ever_one_core::WorkspaceId::new(),
                    connection: "happ_1".into(),
                    repository: String::new(),
                    repo_external_id: None,
                    secret: "app-secret".into(),
                }))
            }
            async fn delivered(&self, _: &str, _: &str, _: bool) -> Result<(), OneError> {
                Ok(())
            }
        }

        let host = GitHubHost::start().await;
        host.github
            .0
            .hooks
            .install(std::sync::Arc::new(Registry))
            .unwrap();
        let body = json!({ "zen": "ok" }).to_string();
        let deliver = |app: &str, secret: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-github-event", "ping".parse().unwrap());
            headers.insert("x-github-delivery", "d-1".parse().unwrap());
            let signature = format!(
                "sha256={}",
                ever_one_crypto::hmac_sha256_hex(secret.as_bytes(), body.as_bytes())
            );
            headers.insert("x-hub-signature-256", signature.parse().unwrap());
            crate::app_webhook(
                State(host.github.clone()),
                Path(app.to_owned()),
                headers,
                Bytes::from(body.clone()),
            )
        };
        assert_eq!(
            deliver("happ_1", "not-the-secret").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            deliver("happ_2", "app-secret").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_ne!(
            deliver("happ_1", "app-secret").await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    /// A-H08-6: a clone token is minted for that one repository with `contents: read`, and the
    /// host refuses it anywhere else. Control: the connection's read token reads both.
    #[tokio::test]
    async fn clone_tokens_open_one_repository_read_only() {
        let host = GitHubHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let other = host.create_repo("other", &[("b.txt", "b")]).await.unwrap();
        let cx = host.cx();
        let lease = host
            .github
            .clone_credential(&cx, &shop, time::Duration::hours(3))
            .await
            .unwrap();
        assert!(lease.narrowed && lease.read_only);
        assert_eq!(lease.repository, "acme/shop");
        assert_eq!(lease.url, "https://github.example/acme/shop.git");
        let minted = host.standin.minted();
        let last = minted.last().unwrap();
        assert_eq!(last.repositories.as_deref(), Some(&["shop".to_owned()][..]));
        assert_eq!(last.permissions, json!({ "contents": "read" }));
        let token = secret_of(&lease.auth);
        assert_eq!(token, last.token);
        assert_eq!(status_with(&host, &token, "/repos/acme/shop").await, 200);
        assert_eq!(status_with(&host, &token, "/repos/acme/other").await, 404);
        // Known-good control: the read token of the same installation sees the other one.
        assert!(host.github.repo_info(&cx, &other).await.unwrap().is_some());
        // Nothing of the secret is printed.
        assert!(!format!("{lease:?}").contains(&token));
    }

    /// A-H08-18: submodules of the same installation ride on the clone token; one outside it is
    /// refused by name.
    #[tokio::test]
    async fn submodules_ride_on_the_clone_token_or_are_refused_by_name() {
        let host = GitHubHost::start().await;
        let app = host.create_repo("app", &[("a.txt", "a")]).await.unwrap();
        let lib = host.create_repo("lib", &[("l.txt", "l")]).await.unwrap();
        let cx = host.cx();
        let ttl = time::Duration::minutes(30);
        let lease = host
            .github
            .clone_credential_with(&cx, &app, std::slice::from_ref(&lib), ttl)
            .await
            .unwrap();
        assert_eq!(lease.submodules, ["acme/lib"]);
        let minted = host.standin.minted();
        assert_eq!(
            minted.last().unwrap().repositories.as_deref(),
            Some(&["app".to_owned(), "lib".to_owned()][..])
        );
        let token = secret_of(&lease.auth);
        assert_eq!(status_with(&host, &token, "/repos/acme/lib").await, 200);
        let outside = RepoRef {
            host: "github".into(),
            owner: "elsewhere".into(),
            repo: "vendored".into(),
        };
        let refused = host
            .github
            .clone_credential_with(&cx, &app, &[outside], ttl)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, OneError::Invalid(why) if why.contains("submodule-outside-connection") && why.contains("elsewhere/vendored")),
            "{refused}"
        );
        let missing = RepoRef {
            host: "github".into(),
            owner: ACCOUNT.into(),
            repo: "not-installed".into(),
        };
        let refused = host
            .github
            .clone_credential_with(&cx, &app, &[missing], ttl)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, OneError::Invalid(why) if why.contains("acme/not-installed")),
            "{refused}"
        );
    }

    /// A personal token cannot be narrowed by GitHub: the lease says so.
    #[tokio::test]
    async fn a_token_connection_clones_as_itself_and_says_so() {
        let host = GitHubHost::start().await.with(GitHubHost::token());
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        let lease = host
            .github
            .clone_credential(&host.cx(), &shop, time::Duration::minutes(10))
            .await
            .unwrap();
        assert!(!lease.narrowed);
        assert_eq!(secret_of(&lease.auth), super::PAT);
        assert!(lease.expires_at.is_some());
        assert!(host.standin.minted().is_empty(), "no installation token");
    }

    /// Decision 22 and A-H08-12: pull requests and the author's permission, read through the
    /// connection with `pull_requests: read`.
    #[tokio::test]
    async fn pull_requests_and_permissions_read_through_the_connection() {
        let host = GitHubHost::start().await;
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
        host.standin.host.update(ACCOUNT, "shop", |r| {
            r.pulls.insert(7, pull(7, "acme/shop", "open"));
            r.pulls.insert(8, pull(8, "mallory/shop", "merged"));
            r.permissions.insert("ada".into(), "maintain".into());
            r.permissions.insert("mallory".into(), "read".into());
        });
        let cx = host.cx();
        let same = host
            .github
            .pull_request(&cx, &shop, 7)
            .await
            .unwrap()
            .unwrap();
        assert!(!same.from_fork);
        assert_eq!(
            (same.state.as_str(), same.head_sha.as_str()),
            ("open", head.as_str())
        );
        assert_eq!(same.labels, ["preview"]);
        let fork = host
            .github
            .pull_request(&cx, &shop, 8)
            .await
            .unwrap()
            .unwrap();
        assert!(
            fork.from_fork,
            "a head in a repository the host does not know"
        );
        assert_eq!(fork.state, "merged");
        assert!(
            host.github
                .pull_request(&cx, &shop, 9)
                .await
                .unwrap()
                .is_none()
        );
        // The pull-request token asked for `pull_requests: read` and nothing writable.
        let pulls = host
            .standin
            .minted()
            .into_iter()
            .find(|m| m.permissions.get("pull_requests").is_some())
            .unwrap();
        assert_eq!(
            pulls.permissions,
            json!({ "contents": "read", "metadata": "read", "pull_requests": "read" })
        );
        let permission = |login: &'static str| {
            let (github, cx, shop) = (host.github.clone(), cx.clone(), shop.clone());
            async move { github.author_permission(&cx, &shop, login).await.unwrap() }
        };
        assert_eq!(permission("ada").await, RepoPermission::Write);
        assert_eq!(permission("mallory").await, RepoPermission::Read);
        assert_eq!(permission("stranger").await, RepoPermission::None);
    }

    /// A-H08-16 (GitHub): a public repository reads without a credential; a private one is not
    /// found, and nothing is listed.
    #[tokio::test]
    async fn public_repositories_read_without_a_credential() {
        let host = GitHubHost::start().await.with(Credential::None);
        let open = host.create_repo("open", &[("a.txt", "a")]).await.unwrap();
        let closed = host.create_repo("closed", &[("b.txt", "b")]).await.unwrap();
        host.standin
            .host
            .update(ACCOUNT, "open", |r| r.private = false);
        let cx = host.cx();
        assert!(
            host.github
                .resolve_ref(&cx, &open, "main")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            host.github
                .list_tree(&cx, &open, "main", "", 10)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(host.github.repo_info(&cx, &closed).await.unwrap().is_none());
        assert!(
            host.github
                .source_repos(&cx, None, 1)
                .await
                .unwrap()
                .is_empty()
        );
        let lease = host
            .github
            .clone_credential(&cx, &open, time::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(lease.auth, CloneAuth::None);
    }

    /// A-H08-13 (the provider's part): a suspended installation is a refusal, which `sources`
    /// turns into `unavailable`; a connection naming another instance is refused before any call.
    #[tokio::test]
    async fn a_suspended_installation_is_forbidden() {
        let host = GitHubHost::start().await;
        let shop = host.create_repo("shop", &[("a.txt", "a")]).await.unwrap();
        host.standin.revoke();
        let refused = host.github.repo_info(&host.cx(), &shop).await.unwrap_err();
        assert!(matches!(refused, OneError::Forbidden(_)), "{refused}");
        let mut elsewhere: SourceCx = host.cx();
        elsewhere.base_url = Some("https://ghe.example".into());
        let refused = host.github.repo_info(&elsewhere, &shop).await.unwrap_err();
        assert!(matches!(refused, OneError::Invalid(_)), "{refused}");
    }
}
