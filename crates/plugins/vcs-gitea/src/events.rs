//! Gitea and Forgejo webhook payloads → the contract's normalised events (spec 029 / H08
//! decision 19): branch pushes are `vcs.push`, tag pushes `vcs.tag`, pull requests
//! `vcs.pull_request` (a `/ever …` comment on one too, as `commented`). Titles, branch names,
//! labels and comments are data only.

use ever_one_core::WorkspaceId;
use ever_one_vcs_api::{
    ChangedFiles, PullRequestAction, PullRequestEvent, Push, PushDetails, comment_command,
};
use serde_json::Value;

/// Who delivered an event: the hook, its workspace and the delivery's id.
pub(crate) struct Meta<'a> {
    /// `hook:<id>`.
    pub(crate) installation: String,
    /// The workspace the hook belongs to.
    pub(crate) workspace: WorkspaceId,
    /// The host's delivery id.
    pub(crate) delivery: &'a str,
}

fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn owner_and_repo(event: &Value) -> Option<(String, String)> {
    let full = event.pointer("/repository/full_name")?.as_str()?;
    let (owner, repo) = full.rsplit_once('/')?;
    Some((owner.to_owned(), repo.to_owned()))
}

/// The host lists at most this many commits in a push payload by default.
const PUSH_COMMITS_MAX: usize = 20;

/// A `push` delivery; the flag says whether it is a tag.
pub(crate) fn push_of(event: &Value, meta: &Meta<'_>) -> Option<(Push, PushDetails, bool)> {
    let git_ref = event.get("ref")?.as_str()?;
    let tag = git_ref.starts_with("refs/tags/");
    if !tag && !git_ref.starts_with("refs/heads/") {
        return None;
    }
    let (owner, repo) = owner_and_repo(event)?;
    let head_sha = text(event, "/after")?;
    let commits = event.get("commits").and_then(Value::as_array);
    let mut files = ChangedFiles::default();
    for c in commits.into_iter().flatten() {
        for (key, list) in [
            ("added", &mut files.added),
            ("modified", &mut files.modified),
            ("removed", &mut files.removed),
        ] {
            for path in c.get(key).and_then(Value::as_array).into_iter().flatten() {
                if let Some(path) = path.as_str()
                    && !list.iter().any(|known| known == path)
                {
                    list.push(path.to_owned());
                }
            }
        }
    }
    let listed = commits.map_or(0, Vec::len);
    let total = event
        .get("total_commits")
        .and_then(Value::as_u64)
        .map_or(listed, |n| usize::try_from(n).unwrap_or(usize::MAX));
    let details = PushDetails {
        repo_id: event.pointer("/repository/id").map(ToString::to_string),
        head_message: commits
            .into_iter()
            .flatten()
            .find(|c| c.get("id").and_then(Value::as_str) == Some(head_sha.as_str()))
            .and_then(|c| text(c, "/message"))
            .or_else(|| {
                text(event, "/head_commit/message")
                    .filter(|_| text(event, "/head_commit/id").as_deref() == Some(&head_sha))
            }),
        files_truncated: listed < total || listed >= PUSH_COMMITS_MAX,
    };
    let push = Push {
        host: "gitea".into(),
        installation: meta.installation.clone(),
        owner,
        repo,
        git_ref: git_ref.to_owned(),
        before: text(event, "/before").unwrap_or_default(),
        head_sha,
        files,
        delivery: meta.delivery.to_owned(),
        workspace: Some(meta.workspace),
    };
    Some((push, details, tag))
}

/// A `pull_request` delivery.
pub(crate) fn pull_request_of(event: &Value, meta: &Meta<'_>) -> Option<PullRequestEvent> {
    let pr = event.get("pull_request")?;
    let merged = pr.get("merged").and_then(Value::as_bool).unwrap_or(false);
    let labels: Vec<String> = pr
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| text(l, "/name"))
        .collect();
    let action = match event.get("action")?.as_str()? {
        "opened" => PullRequestAction::Opened,
        "synchronized" | "edited" => PullRequestAction::Updated,
        "reopened" => PullRequestAction::Reopened,
        "closed" if merged => PullRequestAction::Merged,
        "closed" => PullRequestAction::Closed,
        "label_updated" => PullRequestAction::Labeled,
        "label_cleared" => PullRequestAction::Unlabeled,
        _ => return None,
    };
    let (owner, repo) = owner_and_repo(event)?;
    let head_repo = text(pr, "/head/repo/full_name").unwrap_or_default();
    let from_fork = match (
        pr.pointer("/head/repo/id")
            .or_else(|| pr.pointer("/head/repo_id")),
        pr.pointer("/base/repo/id")
            .or_else(|| pr.pointer("/base/repo_id")),
    ) {
        (Some(head), Some(base)) => head != base,
        // A deleted fork has no head repository: it was a fork.
        _ => true,
    };
    Some(PullRequestEvent {
        host: "gitea".into(),
        installation: meta.installation.clone(),
        owner,
        repo,
        repo_external_id: event.pointer("/repository/id").map(ToString::to_string),
        number: pr.get("number").or_else(|| event.get("number"))?.as_u64()?,
        action,
        head_sha: text(pr, "/head/sha")?,
        head_ref: text(pr, "/head/ref")?,
        head_repo,
        base_ref: text(pr, "/base/ref")?,
        from_fork,
        author_login: text(pr, "/user/login").unwrap_or_default(),
        author_association: None,
        labels,
        draft: pr.get("draft").and_then(Value::as_bool).unwrap_or(false),
        comment: None,
        delivery: meta.delivery.to_owned(),
        workspace: Some(meta.workspace),
    })
}

/// A `pull_request_comment` delivery (or `issue_comment` on a pull request): a new comment whose
/// whole body is a `/ever …` command (spec H12). The delivery does not carry the head: its fields
/// stay empty, and the receiver reads the pull request from the host. An edit counts for nothing.
pub(crate) fn comment_of(event: &Value, meta: &Meta<'_>) -> Option<PullRequestEvent> {
    if event.get("action")?.as_str()? != "created"
        || !event
            .get("is_pull")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return None;
    }
    let issue = event.get("issue")?;
    let comment = comment_command(
        event.pointer("/comment/user/login")?.as_str()?,
        event.pointer("/comment/body")?.as_str()?,
    )?;
    let (owner, repo) = owner_and_repo(event)?;
    Some(PullRequestEvent {
        host: "gitea".into(),
        installation: meta.installation.clone(),
        owner,
        repo,
        repo_external_id: event.pointer("/repository/id").map(ToString::to_string),
        number: issue.get("number")?.as_u64()?,
        action: PullRequestAction::Commented,
        head_sha: String::new(),
        head_ref: String::new(),
        head_repo: String::new(),
        base_ref: String::new(),
        from_fork: false,
        author_login: text(issue, "/user/login").unwrap_or_default(),
        author_association: None,
        labels: issue
            .get("labels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|l| text(l, "/name"))
            .collect(),
        draft: issue
            .pointer("/pull_request/draft")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        comment: Some(comment),
        delivery: meta.delivery.to_owned(),
        workspace: Some(meta.workspace),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_vcs_api::PullRequestAction;
    use serde_json::Value;

    use super::{Meta, comment_of, pull_request_of, push_of};

    fn fixture(name: &str) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join(name);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn meta(workspace: WorkspaceId) -> Meta<'static> {
        Meta {
            installation: "hook:hk_x".into(),
            workspace,
            delivery: "d-1",
        }
    }

    /// A-H08-1 for Gitea and Forgejo: a branch push is a push with its details, a tag push a tag.
    #[test]
    fn pushes_carry_their_details_and_tags_are_tags() {
        let ws = WorkspaceId::new();
        let (push, details, tag) = push_of(&fixture("push-branch.json"), &meta(ws)).unwrap();
        assert!(!tag);
        assert_eq!(push.git_ref, "refs/heads/main");
        assert_eq!((push.owner.as_str(), push.repo.as_str()), ("acme", "shop"));
        assert_eq!(push.workspace, Some(ws));
        assert_eq!(push.files.modified, ["apps/web/cart.ts"]);
        assert_eq!(details.repo_id.as_deref(), Some("12"));
        assert_eq!(
            details.head_message.as_deref(),
            Some("fix: the cart [skip ci]")
        );
        assert!(!details.files_truncated);
        let (tagged, _, tag) = push_of(&fixture("push-tag.json"), &meta(ws)).unwrap();
        assert!(tag);
        assert_eq!(tagged.git_ref, "refs/tags/v1.2.0");
        let mut big = fixture("push-branch.json");
        big["total_commits"] = 45.into();
        assert!(push_of(&big, &meta(ws)).unwrap().1.files_truncated);
    }

    /// A-H08-12 (Gitea): pull requests normalise to the same payload as every host's, with
    /// `from_fork` right for the same repository and for a fork.
    #[test]
    fn pull_requests_normalise() {
        let ws = WorkspaceId::new();
        let same = pull_request_of(&fixture("pull-request-same.json"), &meta(ws)).unwrap();
        assert_eq!(same.action, PullRequestAction::Opened);
        assert!(!same.from_fork);
        assert_eq!(same.number, 7);
        assert_eq!(same.head_ref, "feature/cart");
        assert_eq!(same.base_ref, "main");
        assert_eq!(same.labels, ["preview"]);
        assert_eq!(same.author_login, "ada");
        assert_eq!(same.repo_external_id.as_deref(), Some("12"));
        let fork = pull_request_of(&fixture("pull-request-fork.json"), &meta(ws)).unwrap();
        assert!(fork.from_fork);
        assert_eq!(fork.action, PullRequestAction::Updated);
        assert_eq!(fork.head_repo, "mallory/shop");
        let mut event = fixture("pull-request-same.json");
        event["action"] = "closed".into();
        event["pull_request"]["merged"] = true.into();
        assert_eq!(
            pull_request_of(&event, &meta(ws)).unwrap().action,
            PullRequestAction::Merged
        );
        event["pull_request"]["merged"] = false.into();
        assert_eq!(
            pull_request_of(&event, &meta(ws)).unwrap().action,
            PullRequestAction::Closed
        );
        event["action"] = "assigned".into();
        assert!(pull_request_of(&event, &meta(ws)).is_none());
    }

    /// Spec H12: a `/ever …` comment on a pull request is `commented`, with its writer and
    /// without a head; another comment, an issue's comment or an edit is nothing.
    #[test]
    fn ever_comments_on_pull_requests_normalise() {
        let ws = WorkspaceId::new();
        let c = comment_of(&fixture("pull-request-comment.json"), &meta(ws)).unwrap();
        assert_eq!(c.action, PullRequestAction::Commented);
        assert_eq!(c.number, 8);
        assert_eq!(c.author_login, "mallory");
        assert_eq!(c.labels, ["preview"]);
        assert!(c.head_sha.is_empty(), "read from the host");
        let comment = c.comment.unwrap();
        assert_eq!(
            (comment.login.as_str(), comment.body.as_str()),
            ("ada", "/ever preview")
        );
        let mut other = fixture("pull-request-comment.json");
        other["comment"]["body"] = "nice".into();
        assert!(comment_of(&other, &meta(ws)).is_none());
        let mut edited = fixture("pull-request-comment.json");
        edited["action"] = "edited".into();
        assert!(comment_of(&edited, &meta(ws)).is_none());
        let mut issue = fixture("pull-request-comment.json");
        issue["is_pull"] = false.into();
        assert!(comment_of(&issue, &meta(ws)).is_none());
    }
}
