//! The GitHub REST calls the provider makes. One function per endpoint; status codes map to
//! [`OneError`] the same way everywhere (404 → `None`/not-found, 409/422 → conflict, 401/403 →
//! forbidden, anything else → upstream, which the job queue retries).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_core::OneError;
use ever_one_vcs_api::{ChangedFiles, FileAt, HostAccount, Owner, RepoRef, RepoSummary};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};

/// A GitHub REST client bound to a base URL.
#[derive(Clone)]
pub(crate) struct Api {
    pub(crate) http: reqwest::Client,
    pub(crate) base: String,
}

pub(crate) fn upstream(message: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "github".into(),
        message: message.to_string(),
    }
}

fn rate_pause(headers: &reqwest::header::HeaderMap, now: i64) -> Option<i64> {
    let number = |name: &str| headers.get(name)?.to_str().ok()?.parse::<i64>().ok();
    let reset = (number("x-ratelimit-remaining") == Some(0))
        .then(|| number("x-ratelimit-reset").map(|until| until.saturating_sub(now)))
        .flatten();
    reset
        .max(number("retry-after"))
        .filter(|seconds| *seconds > 0)
}

pub(crate) async fn fail(response: Response) -> OneError {
    let status = response.status();
    let exhausted = response
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|v| v == "0");
    let pause = rate_pause(
        response.headers(),
        time::OffsetDateTime::now_utc().unix_timestamp(),
    );
    let body = response.text().await.unwrap_or_default();
    let detail: String = body.chars().take(300).collect();
    // GitHub answers a rate limit with 403 (or 429): a pause, never a refused grant (which would
    // ask the person to reconnect, or count as "cannot see").
    let limited = status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (exhausted || detail.to_ascii_lowercase().contains("rate limit")));
    if limited {
        // The upstream error body may contain the server's outbound address.
        let seconds = pause.unwrap_or(60);
        return OneError::too_many(format!(
            "GitHub rate limit reached. Wait at least {seconds} seconds before retrying."
        ));
    }
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            OneError::forbidden(format!("GitHub refused ({status}): {detail}"))
        }
        StatusCode::NOT_FOUND => OneError::not_found(format!("GitHub: {detail}")),
        StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => {
            OneError::Conflict(format!("GitHub: {detail}"))
        }
        _ => upstream(format!("{status}: {detail}")),
    }
}

#[test]
fn retry_guidance_respects_both_limits() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-ratelimit-reset", "170".parse().unwrap());
    assert_eq!(rate_pause(&headers, 100), None);
    headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
    assert_eq!(rate_pause(&headers, 100), Some(70));
    headers.insert("retry-after", "90".parse().unwrap());
    assert_eq!(rate_pause(&headers, 100), Some(90));
    headers.insert("retry-after", "invalid".parse().unwrap());
    assert_eq!(rate_pause(&headers, 175), None);
}

pub(crate) fn path_segment(s: &str) -> String {
    s.split('/')
        .map(|part| {
            part.bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (b as char).to_string()
                    }
                    other => format!("%{other:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn decode_content(v: &Value) -> Result<String, OneError> {
    let raw: String = v
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = STANDARD.decode(raw).map_err(upstream)?;
    String::from_utf8(bytes).map_err(|_| OneError::invalid("the file is not UTF-8 text"))
}

fn summary(v: &Value) -> RepoSummary {
    RepoSummary {
        owner: v
            .pointer("/owner/login")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        name: v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        private: v.get("private").and_then(Value::as_bool).unwrap_or(true),
        default_branch: v
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_owned(),
        html_url: v
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

impl Api {
    pub(crate) fn request(&self, method: Method, path: &str, token: &str) -> RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28");
        // No token: a public repository read anonymously (a `none` connection, spec 029).
        if token.is_empty() {
            request
        } else {
            request.bearer_auth(token)
        }
    }

    /// As [`Api::json`], with 422 (GitHub's "no commit found for that ref") read as absent too.
    pub(crate) async fn json_or_absent(
        &self,
        req: RequestBuilder,
    ) -> Result<Option<Value>, OneError> {
        let response = req.send().await.map_err(upstream)?;
        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(fail(response).await);
        }
        response.json().await.map(Some).map_err(upstream)
    }

    pub(crate) async fn json(&self, req: RequestBuilder) -> Result<Option<Value>, OneError> {
        let response = req.send().await.map_err(upstream)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(fail(response).await);
        }
        response.json().await.map(Some).map_err(upstream)
    }

    pub(crate) async fn whoami(&self, token: &str) -> Result<HostAccount, OneError> {
        let v = self
            .json(self.request(Method::GET, "/user", token))
            .await?
            .ok_or_else(|| OneError::forbidden("GitHub token is no longer valid"))?;
        Ok(HostAccount {
            id: v.get("id").map(ToString::to_string).unwrap_or_default(),
            login: v
                .get("login")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            avatar_url: v
                .get("avatar_url")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    pub(crate) async fn owners(&self, token: &str) -> Result<Vec<Owner>, OneError> {
        let me = self.whoami(token).await?;
        let mut out = vec![Owner {
            login: me.login,
            kind: "user".into(),
        }];
        if let Some(Value::Array(orgs)) = self
            .json(self.request(Method::GET, "/user/orgs?per_page=100", token))
            .await?
        {
            out.extend(orgs.iter().filter_map(|o| {
                Some(Owner {
                    login: o.get("login")?.as_str()?.to_owned(),
                    kind: "organization".into(),
                })
            }));
        }
        Ok(out)
    }

    pub(crate) async fn repos(
        &self,
        token: &str,
        owner: &str,
    ) -> Result<Vec<RepoSummary>, OneError> {
        let me = self.whoami(token).await?;
        let path = if me.login.eq_ignore_ascii_case(owner) {
            "/user/repos?affiliation=owner&sort=pushed&per_page=100".to_owned()
        } else {
            format!(
                "/orgs/{}/repos?sort=pushed&per_page=100",
                path_segment(owner)
            )
        };
        Ok(
            match self.json(self.request(Method::GET, &path, token)).await? {
                Some(Value::Array(items)) => items.iter().map(summary).collect(),
                _ => Vec::new(),
            },
        )
    }

    pub(crate) async fn repo(
        &self,
        token: &str,
        repo: &RepoRef,
    ) -> Result<Option<RepoSummary>, OneError> {
        let path = format!(
            "/repos/{}/{}",
            path_segment(&repo.owner),
            path_segment(&repo.repo)
        );
        Ok(self
            .json(self.request(Method::GET, &path, token))
            .await?
            .map(|v| summary(&v)))
    }

    pub(crate) async fn branches(
        &self,
        token: &str,
        repo: &RepoRef,
    ) -> Result<Vec<String>, OneError> {
        let path = format!(
            "/repos/{}/{}/branches?per_page=100",
            path_segment(&repo.owner),
            path_segment(&repo.repo)
        );
        Ok(
            match self.json(self.request(Method::GET, &path, token)).await? {
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(|b| b.get("name")?.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            },
        )
    }

    pub(crate) async fn create_repo(
        &self,
        token: &str,
        owner: &str,
        name: &str,
        private: bool,
    ) -> Result<RepoSummary, OneError> {
        let me = self.whoami(token).await?;
        let path = if me.login.eq_ignore_ascii_case(owner) {
            "/user/repos".to_owned()
        } else {
            format!("/orgs/{}/repos", path_segment(owner))
        };
        let v = self
            .json(
                self.request(Method::POST, &path, token)
                    .json(&json!({ "name": name, "private": private, "auto_init": true })),
            )
            .await?
            .ok_or_else(|| OneError::not_found(format!("GitHub owner `{owner}`")))?;
        Ok(summary(&v))
    }

    /// File names directly under `dir` (`None` when the directory does not exist).
    pub(crate) async fn list_dir(
        &self,
        token: &str,
        repo: &RepoRef,
        dir: &str,
        git_ref: &str,
    ) -> Result<Option<Vec<String>>, OneError> {
        let path = format!(
            "/repos/{}/{}/contents/{}?ref={}",
            path_segment(&repo.owner),
            path_segment(&repo.repo),
            path_segment(dir.trim_end_matches('/')),
            path_segment(git_ref)
        );
        let Some(v) = self.json(self.request(Method::GET, &path, token)).await? else {
            return Ok(None);
        };
        let entries = v.as_array().cloned().unwrap_or_default();
        // The contents API stops at 1,000 entries without saying so: a full listing may be cut
        // short, and a missing name would read as a removed registry entry.
        if entries.len() >= 1000 {
            return Err(upstream("the directory is too long to list in full"));
        }
        Ok(Some(
            entries
                .iter()
                .filter(|e| e.get("type").and_then(Value::as_str) == Some("file"))
                .filter_map(|e| e.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect(),
        ))
    }

    pub(crate) async fn read_file(
        &self,
        token: &str,
        repo: &RepoRef,
        file: &str,
        git_ref: &str,
    ) -> Result<Option<FileAt>, OneError> {
        let path = format!(
            "/repos/{}/{}/contents/{}?ref={}",
            path_segment(&repo.owner),
            path_segment(&repo.repo),
            path_segment(file),
            path_segment(git_ref)
        );
        let Some(v) = self.json(self.request(Method::GET, &path, token)).await? else {
            return Ok(None);
        };
        Ok(Some(FileAt {
            content: decode_content(&v)?,
            sha: v
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the contents API's own parameters"
    )]
    pub(crate) async fn write_file(
        &self,
        token: &str,
        repo: &RepoRef,
        file: &str,
        content: &str,
        message: &str,
        branch: &str,
        prior_sha: Option<&str>,
    ) -> Result<String, OneError> {
        let path = format!(
            "/repos/{}/{}/contents/{}",
            path_segment(&repo.owner),
            path_segment(&repo.repo),
            path_segment(file)
        );
        let mut body = json!({
            "message": message,
            "content": STANDARD.encode(content.as_bytes()),
            "branch": branch,
        });
        if let Some(sha) = prior_sha {
            body["sha"] = json!(sha);
        }
        let v = self
            .json(self.request(Method::PUT, &path, token).json(&body))
            .await?
            .ok_or_else(|| OneError::not_found(format!("{}/{}", repo.owner, repo.repo)))?;
        Ok(v.pointer("/commit/sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    pub(crate) async fn delete_file(
        &self,
        token: &str,
        repo: &RepoRef,
        file: &str,
        message: &str,
        branch: &str,
        sha: &str,
    ) -> Result<(), OneError> {
        let path = format!(
            "/repos/{}/{}/contents/{}",
            path_segment(&repo.owner),
            path_segment(&repo.repo),
            path_segment(file)
        );
        self.json(
            self.request(Method::DELETE, &path, token)
                .json(&json!({ "message": message, "sha": sha, "branch": branch })),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn readme(
        &self,
        token: &str,
        repo: &RepoRef,
    ) -> Result<Option<String>, OneError> {
        let path = format!(
            "/repos/{}/{}/readme",
            path_segment(&repo.owner),
            path_segment(&repo.repo)
        );
        match self.json(self.request(Method::GET, &path, token)).await? {
            Some(v) => decode_content(&v).map(Some),
            None => Ok(None),
        }
    }

    pub(crate) async fn head(
        &self,
        token: &str,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<Option<String>, OneError> {
        let path = format!(
            "/repos/{}/{}/branches/{}",
            path_segment(&repo.owner),
            path_segment(&repo.repo),
            path_segment(branch)
        );
        Ok(self
            .json(self.request(Method::GET, &path, token))
            .await?
            .and_then(|v| v.pointer("/commit/sha")?.as_str().map(str::to_owned)))
    }

    pub(crate) async fn compare(
        &self,
        token: &str,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        let path = format!(
            "/repos/{}/{}/compare/{}...{}",
            path_segment(&repo.owner),
            path_segment(&repo.repo),
            path_segment(base),
            path_segment(head)
        );
        let Some(v) = self.json(self.request(Method::GET, &path, token)).await? else {
            return Ok(None);
        };
        Ok(Some(changed_files(&v)))
    }

    /// The app installations the person's user token can see (`GET /user/installations`), as
    /// `(installation id, account login)`: the linking proof of spec 029 / H08 decision 4.
    pub(crate) async fn user_installations(
        &self,
        token: &str,
    ) -> Result<Vec<(String, String)>, OneError> {
        let mut out = Vec::new();
        for page in 1..=10 {
            let path = format!("/user/installations?per_page=100&page={page}");
            let Some(v) = self.json(self.request(Method::GET, &path, token)).await? else {
                break;
            };
            let items = v
                .get("installations")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let full = items.len() == 100;
            out.extend(items.iter().filter_map(|i| {
                Some((
                    i.get("id")?.to_string(),
                    i.pointer("/account/login")?.as_str()?.to_owned(),
                ))
            }));
            if !full {
                break;
            }
        }
        Ok(out)
    }

    /// Whether a token sees at least one repository (the linking proof for a token).
    pub(crate) async fn sees_a_repo(&self, token: &str) -> Result<bool, OneError> {
        Ok(matches!(
            self.json(self.request(Method::GET, "/user/repos?per_page=1", token))
                .await?,
            Some(Value::Array(items)) if !items.is_empty()
        ))
    }

    /// Exchanges an app JWT for the repo's installation id.
    pub(crate) async fn installation_for(
        &self,
        jwt: &str,
        repo: &RepoRef,
    ) -> Result<Option<String>, OneError> {
        let path = format!(
            "/repos/{}/{}/installation",
            path_segment(&repo.owner),
            path_segment(&repo.repo)
        );
        Ok(self
            .json(self.request(Method::GET, &path, jwt))
            .await?
            .and_then(|v| v.get("id").map(ToString::to_string)))
    }

    /// Mints a one-hour installation token.
    pub(crate) async fn installation_token(
        &self,
        jwt: &str,
        installation: &str,
    ) -> Result<String, OneError> {
        let path = format!(
            "/app/installations/{}/access_tokens",
            path_segment(installation)
        );
        // The watch only reads (R56): the token is narrowed to contents and metadata, read-only,
        // whatever else the App was granted.
        let narrowed = self.request(Method::POST, &path, jwt).json(
            &serde_json::json!({ "permissions": { "contents": "read", "metadata": "read" } }),
        );
        self.json(narrowed)
            .await?
            .and_then(|v| v.get("token")?.as_str().map(str::to_owned))
            .ok_or_else(|| upstream("no installation token in the response"))
    }
}

/// The paths a compare touched; renames count as removed + added, copies as added.
pub(crate) fn changed_files(compare: &Value) -> ChangedFiles {
    let mut out = ChangedFiles::default();
    for f in compare
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = f.get("filename").and_then(Value::as_str) else {
            continue;
        };
        match f
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("modified")
        {
            "added" | "copied" => out.added.push(name.to_owned()),
            "removed" => out.removed.push(name.to_owned()),
            "renamed" => {
                if let Some(prev) = f.get("previous_filename").and_then(Value::as_str) {
                    out.removed.push(prev.to_owned());
                }
                out.added.push(name.to_owned());
            }
            _ => out.modified.push(name.to_owned()),
        }
    }
    out
}

/// The union of a push's commits' added/modified/removed (falling back to `head_commit`).
pub(crate) fn push_files(payload: &Value) -> ChangedFiles {
    let mut out = ChangedFiles::default();
    let mut take = |c: &Value| {
        for (key, list) in [
            ("added", &mut out.added),
            ("modified", &mut out.modified),
            ("removed", &mut out.removed),
        ] {
            for p in c.get(key).and_then(Value::as_array).into_iter().flatten() {
                if let Some(p) = p.as_str()
                    && !list.iter().any(|x| x == p)
                {
                    list.push(p.to_owned());
                }
            }
        }
    };
    match payload.get("commits").and_then(Value::as_array) {
        Some(commits) if !commits.is_empty() => commits.iter().for_each(&mut take),
        _ => {
            if let Some(head) = payload.get("head_commit") {
                take(head);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{changed_files, path_segment, push_files};

    #[test]
    fn renames_are_removed_plus_added() {
        let c = changed_files(&json!({ "files": [
            { "filename": "b.md", "status": "renamed", "previous_filename": "a.md" },
            { "filename": "c.md", "status": "added" },
            { "filename": "d.md", "status": "changed" },
        ]}));
        assert_eq!(c.removed, ["a.md"]);
        assert_eq!(c.added, ["b.md", "c.md"]);
        assert_eq!(c.modified, ["d.md"]);
    }

    #[test]
    fn push_files_union_commits() {
        let f = push_files(&json!({ "commits": [
            { "added": ["x"], "modified": ["y"], "removed": [] },
            { "added": [], "modified": ["y", "z"], "removed": ["w"] },
        ]}));
        assert_eq!(f.added, ["x"]);
        assert_eq!(f.modified, ["y", "z"]);
        assert_eq!(f.removed, ["w"]);
    }

    #[test]
    fn path_segments_escape_but_keep_slashes() {
        assert_eq!(path_segment("projects/a b.yml"), "projects/a%20b.yml");
    }
}
