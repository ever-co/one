//! Bitbucket Cloud webhook payloads → the contract's normalised events (spec 029 / H08
//! decision 19). A `repo:push` delivery carries one change per ref: each becomes its own
//! `vcs.push` (a branch) or `vcs.tag` (a tag), with the delivery id `<request>:<index>`. A push
//! lists no files, so every one says its list is cut short and routing compares. Pull requests
//! (`pullrequest:*`) become `vcs.pull_request`; their head is a short hash. A new comment whose
//! whole body is a `/ever …` command is `commented` (spec H12). Titles, branch names and
//! comments are data only.

use ever_one_core::WorkspaceId;
use ever_one_vcs_api::{
    ChangedFiles, PullRequestAction, PullRequestEvent, Push, PushDetails, comment_command,
};
use serde_json::Value;

/// Who delivered an event: the hook, its workspace and the request's id.
pub(crate) struct Meta<'a> {
    /// `hook:<id>`.
    pub(crate) installation: String,
    /// The workspace the hook belongs to.
    pub(crate) workspace: WorkspaceId,
    /// `X-Request-UUID`.
    pub(crate) delivery: &'a str,
}

fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The commit id a deleted ref is routed with.
const ZERO: &str = "0000000000000000000000000000000000000000";

fn owner_and_repo(event: &Value) -> Option<(String, String)> {
    let full = text(event, "/repository/full_name")?;
    let (owner, repo) = full.split_once('/')?;
    Some((owner.to_owned(), repo.to_owned()))
}

/// The ref of one side of a change (`refs/heads/x`, `refs/tags/v1`) and its commit.
fn side(change: &Value, which: &str) -> Option<(String, bool, String)> {
    let s = change.get(which).filter(|s| !s.is_null())?;
    let name = text(s, "/name")?;
    let tag = match text(s, "/type").as_deref() {
        Some("branch" | "named_branch") => false,
        Some("tag" | "annotated_tag") => true,
        _ => return None,
    };
    let git_ref = if tag {
        format!("refs/tags/{name}")
    } else {
        format!("refs/heads/{name}")
    };
    Some((git_ref, tag, text(s, "/target/hash").unwrap_or_default()))
}

/// Every ref change of a `repo:push` delivery, in order; the flag says whether it is a tag.
pub(crate) fn pushes_of(event: &Value, meta: &Meta<'_>) -> Vec<(Push, PushDetails, bool)> {
    let Some((owner, repo)) = owner_and_repo(event) else {
        return Vec::new();
    };
    let changes = event
        .pointer("/push/changes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        let new = side(change, "new");
        let old = side(change, "old");
        // A created or moved ref has a new side; a deleted one only an old side, routed with an
        // all-zero head.
        let (git_ref, tag, head_sha) = match (&new, &old) {
            (Some(n), _) => n.clone(),
            (None, Some((r, t, _))) => (r.clone(), *t, ZERO.to_owned()),
            (None, None) => continue,
        };
        let head_message = change
            .pointer("/new/target/message")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let details = PushDetails {
            repo_id: text(event, "/repository/uuid"),
            head_message,
            // A push lists no files: routing compares.
            files_truncated: true,
        };
        let push = Push {
            host: "bitbucket".into(),
            installation: meta.installation.clone(),
            owner: owner.clone(),
            repo: repo.clone(),
            git_ref,
            before: old.map_or_else(|| ZERO.to_owned(), |(_, _, sha)| sha),
            head_sha,
            files: ChangedFiles::default(),
            delivery: format!("{}:{index}", meta.delivery),
            workspace: Some(meta.workspace),
        };
        out.push((push, details, tag));
    }
    out
}

/// Whether a pull request's source repository is another than its destination.
pub(crate) fn from_fork(pr: &Value) -> bool {
    match (
        text(pr, "/source/repository/uuid"),
        text(pr, "/destination/repository/uuid"),
    ) {
        (Some(head), Some(base)) => head != base,
        // A deleted fork has no repository: it was a fork.
        _ => true,
    }
}

/// A `pullrequest:*` delivery (`kind` is its `X-Event-Key`).
pub(crate) fn pull_request_of(
    event: &Value,
    kind: &str,
    meta: &Meta<'_>,
) -> Option<PullRequestEvent> {
    let pr = event.get("pullrequest")?;
    let mut comment = None;
    let action = match kind {
        "pullrequest:created" => PullRequestAction::Opened,
        "pullrequest:updated" => PullRequestAction::Updated,
        "pullrequest:fulfilled" => PullRequestAction::Merged,
        "pullrequest:rejected" => PullRequestAction::Closed,
        "pullrequest:comment_created" => {
            comment = Some(comment_command(
                &text(event, "/comment/user/nickname")?,
                &text(event, "/comment/content/raw")?,
            )?);
            PullRequestAction::Commented
        }
        _ => return None,
    };
    let (owner, repo) = owner_and_repo(event)?;
    Some(PullRequestEvent {
        host: "bitbucket".into(),
        installation: meta.installation.clone(),
        owner,
        repo,
        repo_external_id: text(event, "/repository/uuid"),
        number: pr.get("id")?.as_u64()?,
        action,
        head_sha: text(pr, "/source/commit/hash")?,
        head_ref: text(pr, "/source/branch/name")?,
        head_repo: text(pr, "/source/repository/full_name").unwrap_or_default(),
        base_ref: text(pr, "/destination/branch/name")?,
        from_fork: from_fork(pr),
        author_login: text(pr, "/author/nickname").unwrap_or_default(),
        author_association: None,
        labels: Vec::new(),
        draft: pr.get("draft").and_then(Value::as_bool).unwrap_or(false),
        comment,
        delivery: meta.delivery.to_owned(),
        workspace: Some(meta.workspace),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_vcs_api::PullRequestAction;
    use serde_json::Value;

    use super::{Meta, ZERO, pull_request_of, pushes_of};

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
            delivery: "req-1",
        }
    }

    /// A-H08-1 for Bitbucket: every ref change of one delivery is an event of its own (a branch
    /// a push, a tag a tag, a deleted branch routed with a zero head), and none lists files.
    #[test]
    fn each_ref_change_is_one_event_and_tags_are_tags() {
        let ws = WorkspaceId::new();
        let all = pushes_of(&fixture("push-changes.json"), &meta(ws));
        assert_eq!(all.len(), 3);
        let (push, details, tag) = &all[0];
        assert!(!tag);
        assert_eq!(push.git_ref, "refs/heads/main");
        assert_eq!((push.owner.as_str(), push.repo.as_str()), ("acme", "shop"));
        assert_eq!(push.head_sha, "b".repeat(40));
        assert_eq!(push.before, "a".repeat(40));
        assert_eq!(push.delivery, "req-1:0");
        assert_eq!(push.workspace, Some(ws));
        assert!(details.files_truncated && push.files.added.is_empty());
        assert_eq!(
            details.head_message.as_deref(),
            Some("fix: the cart [skip ci]\n")
        );
        assert_eq!(
            details.repo_id.as_deref(),
            Some("{7d1b7a3e-1f6a-4c55-9c3e-5c3f0c2b1a11}")
        );
        let (tagged, _, tag) = &all[1];
        assert!(tag);
        assert_eq!(tagged.git_ref, "refs/tags/v1.2.0");
        assert_eq!(tagged.before, ZERO);
        assert_eq!(tagged.delivery, "req-1:1");
        let (deleted, _, tag) = &all[2];
        assert!(!tag);
        assert_eq!(deleted.git_ref, "refs/heads/old");
        assert_eq!(deleted.head_sha, ZERO);
        let mut nothing = fixture("push-changes.json");
        nothing["push"]["changes"] = Value::Array(Vec::new());
        assert_eq!(
            pushes_of(&nothing, &meta(ws)),
            Vec::<(ever_one_vcs_api::Push, ever_one_vcs_api::PushDetails, bool)>::new()
        );
    }

    /// A-H08-12 (Bitbucket): pull requests normalise to the same payload as every host's, with
    /// `from_fork` right for the same repository and for a fork.
    #[test]
    fn pull_requests_normalise() {
        let ws = WorkspaceId::new();
        let same = pull_request_of(
            &fixture("pull-request-same.json"),
            "pullrequest:created",
            &meta(ws),
        )
        .unwrap();
        assert_eq!(same.action, PullRequestAction::Opened);
        assert!(!same.from_fork);
        assert_eq!(same.number, 7);
        assert_eq!(same.head_ref, "feature/cart");
        assert_eq!(same.head_sha, "c0ffee123456");
        assert_eq!(same.base_ref, "main");
        assert_eq!(same.author_login, "ada");
        assert_eq!(
            same.repo_external_id.as_deref(),
            Some("{7d1b7a3e-1f6a-4c55-9c3e-5c3f0c2b1a11}")
        );
        let fork = pull_request_of(
            &fixture("pull-request-fork.json"),
            "pullrequest:updated",
            &meta(ws),
        )
        .unwrap();
        assert!(fork.from_fork);
        assert_eq!(fork.action, PullRequestAction::Updated);
        assert_eq!(fork.head_repo, "mallory/shop");
        for (kind, want) in [
            ("pullrequest:fulfilled", Some(PullRequestAction::Merged)),
            ("pullrequest:rejected", Some(PullRequestAction::Closed)),
            ("pullrequest:comment_created", None),
        ] {
            let got = pull_request_of(&fixture("pull-request-same.json"), kind, &meta(ws));
            assert_eq!(got.map(|p| p.action), want, "{kind}");
        }
    }

    /// Spec H12: a new `/ever …` comment is `commented`, with its writer and the head; another
    /// comment is nothing.
    #[test]
    fn ever_comments_on_pull_requests_normalise() {
        let ws = WorkspaceId::new();
        let mut event = fixture("pull-request-fork.json");
        event["comment"] = serde_json::json!({ "content": { "raw": "/ever preview" },
                                               "user": { "nickname": "ada" } });
        let c = pull_request_of(&event, "pullrequest:comment_created", &meta(ws)).unwrap();
        assert_eq!(c.action, PullRequestAction::Commented);
        assert!(c.from_fork);
        assert_ne!(c.head_sha, "");
        let comment = c.comment.unwrap();
        assert_eq!(
            (comment.login.as_str(), comment.body.as_str()),
            ("ada", "/ever preview")
        );
        event["comment"]["content"]["raw"] = "ship it".into();
        assert!(pull_request_of(&event, "pullrequest:comment_created", &meta(ws)).is_none());
    }
}
