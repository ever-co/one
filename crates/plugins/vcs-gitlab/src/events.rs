//! GitLab hook payloads → the contract's normalised events (spec 029 / H08 decision 19): branch
//! pushes stay `vcs.push` (with [`PushDetails`] beside the unchanged payload), tag pushes become
//! `vcs.tag`, merge requests `vcs.pull_request` (a `/ever …` note on one too, as `commented`).
//! Titles, branch names, labels and notes are data only.

use ever_one_core::WorkspaceId;
use ever_one_vcs_api::source::is_zero_sha;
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
    /// GitLab's event UUID.
    pub(crate) delivery: &'a str,
}

fn text(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn owner_and_repo(event: &Value, pointer: &str) -> Option<(String, String)> {
    let path = event.pointer(pointer).and_then(Value::as_str)?;
    let (owner, repo) = path.rsplit_once('/')?;
    Some((owner.to_owned(), repo.to_owned()))
}

/// A `Push Hook` or `Tag Push Hook` delivery; the flag says whether it is a tag.
pub(crate) fn push_of(event: &Value, meta: &Meta<'_>) -> Option<(Push, PushDetails, bool)> {
    let git_ref = event.get("ref")?.as_str()?;
    let tag = git_ref.starts_with("refs/tags/");
    if !tag && !git_ref.starts_with("refs/heads/") {
        return None;
    }
    let (owner, repo) = owner_and_repo(event, "/project/path_with_namespace")?;
    let after = text(event, "/after").unwrap_or_default();
    // An annotated tag's `after` is the tag object: the commit is `checkout_sha`.
    let head_sha = if tag && !is_zero_sha(&after) {
        text(event, "/checkout_sha").unwrap_or(after)
    } else {
        after
    };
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
        .get("total_commits_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let details = PushDetails {
        repo_id: event.pointer("/project/id").map(ToString::to_string),
        // A tag's `message` is the tag's own: the commit's is asked of the host when needed.
        head_message: if tag {
            None
        } else {
            commits.into_iter().flatten().find_map(|c| {
                (c.get("id").and_then(Value::as_str) == Some(head_sha.as_str()))
                    .then(|| text(c, "/message"))
                    .flatten()
            })
        },
        // GitLab lists at most 20 commits: a bigger push changes more than it names.
        files_truncated: u64::try_from(listed).unwrap_or(u64::MAX) < total,
    };
    let push = Push {
        host: "gitlab".into(),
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

fn label_titles(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l.get("title").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

/// A `Merge Request Hook` delivery. The author's login is known only when the person acting is
/// the author (the payload names the author by id alone); otherwise it is empty, and whoever
/// decides on trust treats an unknown author as untrusted.
pub(crate) fn merge_request_of(event: &Value, meta: &Meta<'_>) -> Option<PullRequestEvent> {
    let mr = event.get("object_attributes")?;
    let labels = label_titles(event.get("labels"));
    let action = match mr.get("action").and_then(Value::as_str)? {
        "open" => PullRequestAction::Opened,
        "reopen" => PullRequestAction::Reopened,
        "close" => PullRequestAction::Closed,
        "merge" => PullRequestAction::Merged,
        "update" => {
            let pushed = mr.get("oldrev").is_some_and(|v| !v.is_null());
            match event.pointer("/changes/labels") {
                Some(change) if !pushed => {
                    let before = label_titles(change.get("previous")).len();
                    let now = label_titles(change.get("current")).len();
                    if now >= before {
                        PullRequestAction::Labeled
                    } else {
                        PullRequestAction::Unlabeled
                    }
                }
                _ => PullRequestAction::Updated,
            }
        }
        _ => return None,
    };
    let (owner, repo) = owner_and_repo(event, "/project/path_with_namespace")?;
    let source = mr.get("source_project_id").and_then(Value::as_i64);
    let target = mr.get("target_project_id").and_then(Value::as_i64);
    let author_login = if event.pointer("/user/id").and_then(Value::as_i64)
        == mr.get("author_id").and_then(Value::as_i64)
    {
        text(event, "/user/username").unwrap_or_default()
    } else {
        String::new()
    };
    Some(PullRequestEvent {
        host: "gitlab".into(),
        installation: meta.installation.clone(),
        owner,
        repo,
        repo_external_id: event.pointer("/project/id").map(ToString::to_string),
        number: mr.get("iid")?.as_u64()?,
        action,
        head_sha: text(mr, "/last_commit/id")?,
        head_ref: text(mr, "/source_branch")?,
        head_repo: text(mr, "/source/path_with_namespace").unwrap_or_default(),
        base_ref: text(mr, "/target_branch")?,
        from_fork: source != target,
        author_login,
        author_association: None,
        labels,
        draft: ["draft", "work_in_progress"]
            .iter()
            .any(|k| mr.get(*k).and_then(Value::as_bool).unwrap_or(false)),
        comment: None,
        delivery: meta.delivery.to_owned(),
        workspace: Some(meta.workspace),
    })
}

/// A `Note Hook` delivery: a new note on a merge request whose whole body is a `/ever …` command
/// (spec H12), with the merge request's head as the note carries it (the receiver still reads it
/// from the host). The author's login is not in the payload. An edited note counts for nothing.
pub(crate) fn note_of(event: &Value, meta: &Meta<'_>) -> Option<PullRequestEvent> {
    let note = event.get("object_attributes")?;
    if note.get("noteable_type").and_then(Value::as_str)? != "MergeRequest"
        || note
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|a| a != "create")
    {
        return None;
    }
    let comment = comment_command(
        event.pointer("/user/username").and_then(Value::as_str)?,
        note.get("note").and_then(Value::as_str)?,
    )?;
    let mr = event.get("merge_request")?;
    let (owner, repo) = owner_and_repo(event, "/project/path_with_namespace")?;
    let source = mr.get("source_project_id").and_then(Value::as_i64);
    let target = mr.get("target_project_id").and_then(Value::as_i64);
    Some(PullRequestEvent {
        host: "gitlab".into(),
        installation: meta.installation.clone(),
        owner,
        repo,
        repo_external_id: event.pointer("/project/id").map(ToString::to_string),
        number: mr.get("iid")?.as_u64()?,
        action: PullRequestAction::Commented,
        head_sha: text(mr, "/last_commit/id").unwrap_or_default(),
        head_ref: text(mr, "/source_branch").unwrap_or_default(),
        head_repo: text(mr, "/source/path_with_namespace").unwrap_or_default(),
        base_ref: text(mr, "/target_branch").unwrap_or_default(),
        from_fork: source != target,
        author_login: String::new(),
        author_association: None,
        labels: label_titles(mr.get("labels")),
        draft: ["draft", "work_in_progress"]
            .iter()
            .any(|k| mr.get(*k).and_then(Value::as_bool).unwrap_or(false)),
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

    use super::{Meta, merge_request_of, note_of, push_of};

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
            delivery: "uuid-1",
        }
    }

    /// A-H08-1 for GitLab: a branch push keeps `Push` exactly (plus the details); a tag push is a
    /// tag whose head is the commit, not the tag object.
    #[test]
    fn pushes_carry_their_details_and_tags_are_tags() {
        let ws = WorkspaceId::new();
        let (push, details, tag) = push_of(&fixture("push-branch.json"), &meta(ws)).unwrap();
        assert!(!tag);
        assert_eq!(push.git_ref, "refs/heads/main");
        assert_eq!(
            (push.owner.as_str(), push.repo.as_str()),
            ("acme/platform", "shop")
        );
        assert_eq!(push.workspace, Some(ws));
        assert_eq!(push.files.modified, ["apps/web/cart.ts"]);
        assert_eq!(details.repo_id.as_deref(), Some("15"));
        assert_eq!(details.head_message.as_deref(), Some("fix: the cart"));
        assert!(!details.files_truncated);
        let (tagged, details, tag) = push_of(&fixture("push-tag.json"), &meta(ws)).unwrap();
        assert!(tag);
        assert_eq!(tagged.git_ref, "refs/tags/v1.2.0");
        assert_eq!(
            tagged.head_sha, "da1560886d4f094c3e6c9ef40349f7d38b5d27d7",
            "the commit, not the annotated tag object"
        );
        assert_eq!(details.head_message, None);
        let mut big = fixture("push-branch.json");
        big["total_commits_count"] = 45.into();
        assert!(push_of(&big, &meta(ws)).unwrap().1.files_truncated);
        let mut other = fixture("push-branch.json");
        other["ref"] = "refs/merge-requests/1/head".into();
        assert!(push_of(&other, &meta(ws)).is_none());
    }

    /// A-H08-12 (GitLab): merge requests normalise to the same payload as every host's, with
    /// `from_fork` right for the same project and for a fork.
    #[test]
    fn merge_requests_normalise() {
        let ws = WorkspaceId::new();
        let same = merge_request_of(&fixture("merge-request-same.json"), &meta(ws)).unwrap();
        assert_eq!(same.action, PullRequestAction::Opened);
        assert!(!same.from_fork);
        assert_eq!(same.number, 7);
        assert_eq!(same.head_ref, "feature/cart");
        assert_eq!(same.base_ref, "main");
        assert_eq!(same.labels, ["preview"]);
        assert_eq!(same.repo_external_id.as_deref(), Some("15"));
        assert_eq!(same.author_login, "ada", "the author opened it");
        let fork = merge_request_of(&fixture("merge-request-fork.json"), &meta(ws)).unwrap();
        assert!(fork.from_fork);
        assert_eq!(fork.action, PullRequestAction::Updated);
        assert_eq!(fork.head_repo, "mallory/shop");
        assert_eq!(
            fork.author_login, "",
            "someone else acted: the author is not known from the payload"
        );
        let mut event = fixture("merge-request-same.json");
        for (action, want) in [
            ("merge", PullRequestAction::Merged),
            ("close", PullRequestAction::Closed),
            ("reopen", PullRequestAction::Reopened),
        ] {
            event["object_attributes"]["action"] = action.into();
            assert_eq!(merge_request_of(&event, &meta(ws)).unwrap().action, want);
        }
        event["object_attributes"]["action"] = "update".into();
        event["changes"] = serde_json::json!({ "labels": {
            "previous": [], "current": [{ "title": "preview" }] } });
        assert_eq!(
            merge_request_of(&event, &meta(ws)).unwrap().action,
            PullRequestAction::Labeled
        );
        event["object_attributes"]["action"] = "approved".into();
        assert!(merge_request_of(&event, &meta(ws)).is_none());
    }

    /// Spec H12: a `/ever …` note on a merge request is `commented`, with its writer; another
    /// note, an issue's note or an edit is nothing.
    #[test]
    fn ever_notes_on_merge_requests_normalise() {
        let ws = WorkspaceId::new();
        let note = note_of(&fixture("note-merge-request.json"), &meta(ws)).unwrap();
        assert_eq!(note.action, PullRequestAction::Commented);
        assert_eq!(note.number, 8);
        assert!(note.from_fork);
        assert_eq!(note.head_ref, "feature/cart");
        assert_eq!(note.labels, ["preview"]);
        let comment = note.comment.unwrap();
        assert_eq!(
            (comment.login.as_str(), comment.body.as_str()),
            ("ada", "/ever preview")
        );
        let mut other = fixture("note-merge-request.json");
        other["object_attributes"]["note"] = "LGTM".into();
        assert!(note_of(&other, &meta(ws)).is_none());
        let mut edited = fixture("note-merge-request.json");
        edited["object_attributes"]["action"] = "update".into();
        assert!(note_of(&edited, &meta(ws)).is_none());
        let mut issue = fixture("note-merge-request.json");
        issue["object_attributes"]["noteable_type"] = "Issue".into();
        assert!(note_of(&issue, &meta(ws)).is_none());
    }
}
