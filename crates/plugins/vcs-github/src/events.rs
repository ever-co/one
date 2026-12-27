//! GitHub webhook payloads → the contract's normalised events (spec 029 / H08 decision 19):
//! branch pushes stay `vcs.push` (with [`PushDetails`] added), tag pushes become `vcs.tag`, pull
//! requests `vcs.pull_request` (a `/ever …` comment on one too, as `commented`), published
//! container packages `vcs.package_published`. Titles, branch names, labels and comments are
//! data only.

use ever_one_vcs_api::{
    PackagePublished, PullRequestAction, PullRequestEvent, Push, PushDetails, comment_command,
};
use serde_json::Value;

/// GitHub lists at most this many commits in a push payload.
const PUSH_COMMITS_MAX: usize = 20;

fn s<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

/// A push (branch or tag) with what routing needs beyond [`Push`].
pub(crate) fn parse_any_push(payload: &Value, delivery: &str) -> Option<(Push, PushDetails)> {
    let git_ref = s(payload, "/ref")?;
    if !git_ref.starts_with("refs/heads/") && !git_ref.starts_with("refs/tags/") {
        return None;
    }
    let push = Push {
        host: "github".into(),
        installation: payload
            .pointer("/installation/id")
            .map(ToString::to_string)
            .unwrap_or_default(),
        owner: s(payload, "/repository/owner/login")
            .or_else(|| s(payload, "/repository/owner/name"))?
            .to_owned(),
        repo: s(payload, "/repository/name")?.to_owned(),
        git_ref: git_ref.to_owned(),
        before: s(payload, "/before").unwrap_or_default().to_owned(),
        head_sha: s(payload, "/after")?.to_owned(),
        files: crate::api::push_files(payload),
        delivery: delivery.to_owned(),
        workspace: None,
    };
    let listed = payload
        .get("commits")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let details = PushDetails {
        repo_id: payload.pointer("/repository/id").map(ToString::to_string),
        head_message: s(payload, "/head_commit/message").map(str::to_owned),
        // GitHub cuts the commit list at 20; a longer push may change more than it lists.
        files_truncated: listed >= PUSH_COMMITS_MAX,
    };
    Some((push, details))
}

fn labels(pr: &Value) -> Vec<String> {
    pr.get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

/// A `pull_request` delivery.
pub(crate) fn parse_pull_request(payload: &Value, delivery: &str) -> Option<PullRequestEvent> {
    let pr = payload.get("pull_request")?;
    let merged = pr.get("merged").and_then(Value::as_bool).unwrap_or(false);
    let action = match s(payload, "/action")? {
        "opened" => PullRequestAction::Opened,
        "synchronize" | "edited" | "ready_for_review" | "converted_to_draft" => {
            PullRequestAction::Updated
        }
        "reopened" => PullRequestAction::Reopened,
        "closed" if merged => PullRequestAction::Merged,
        "closed" => PullRequestAction::Closed,
        "labeled" => PullRequestAction::Labeled,
        "unlabeled" => PullRequestAction::Unlabeled,
        _ => return None,
    };
    let head_repo = s(pr, "/head/repo/full_name").unwrap_or_default().to_owned();
    let base_repo = s(pr, "/base/repo/full_name").unwrap_or_default();
    let from_fork = match (pr.pointer("/head/repo/id"), pr.pointer("/base/repo/id")) {
        (Some(h), Some(b)) => h != b,
        // A deleted fork has no head repository: it was a fork.
        (None, _) => true,
        _ => !head_repo.eq_ignore_ascii_case(base_repo),
    };
    Some(PullRequestEvent {
        host: "github".into(),
        installation: payload
            .pointer("/installation/id")
            .map(ToString::to_string)
            .unwrap_or_default(),
        owner: s(payload, "/repository/owner/login")?.to_owned(),
        repo: s(payload, "/repository/name")?.to_owned(),
        repo_external_id: payload.pointer("/repository/id").map(ToString::to_string),
        number: pr.get("number")?.as_u64()?,
        action,
        head_sha: s(pr, "/head/sha")?.to_owned(),
        head_ref: s(pr, "/head/ref")?.to_owned(),
        head_repo,
        base_ref: s(pr, "/base/ref")?.to_owned(),
        from_fork,
        author_login: s(pr, "/user/login").unwrap_or_default().to_owned(),
        author_association: s(pr, "/author_association").map(str::to_owned),
        labels: labels(pr),
        draft: pr.get("draft").and_then(Value::as_bool).unwrap_or(false),
        comment: None,
        delivery: delivery.to_owned(),
        workspace: None,
    })
}

/// An `issue_comment` delivery: a new comment on a pull request whose whole body is a `/ever …`
/// command (spec H12). The delivery does not carry the head: its fields stay empty, and the
/// receiver reads the pull request from the host. An edited or deleted comment counts for nothing.
pub(crate) fn parse_comment(payload: &Value, delivery: &str) -> Option<PullRequestEvent> {
    if s(payload, "/action")? != "created" {
        return None;
    }
    let issue = payload.get("issue")?;
    // An issue's comment, not a pull request's.
    issue.get("pull_request")?;
    let comment = comment_command(
        s(payload, "/comment/user/login")?,
        s(payload, "/comment/body")?,
    )?;
    Some(PullRequestEvent {
        host: "github".into(),
        installation: payload
            .pointer("/installation/id")
            .map(ToString::to_string)
            .unwrap_or_default(),
        owner: s(payload, "/repository/owner/login")?.to_owned(),
        repo: s(payload, "/repository/name")?.to_owned(),
        repo_external_id: payload.pointer("/repository/id").map(ToString::to_string),
        number: issue.get("number")?.as_u64()?,
        action: PullRequestAction::Commented,
        head_sha: String::new(),
        head_ref: String::new(),
        head_repo: String::new(),
        base_ref: String::new(),
        from_fork: false,
        author_login: s(issue, "/user/login").unwrap_or_default().to_owned(),
        author_association: s(issue, "/author_association").map(str::to_owned),
        labels: labels(issue),
        draft: issue.get("draft").and_then(Value::as_bool).unwrap_or(false),
        comment: Some(comment),
        delivery: delivery.to_owned(),
        workspace: None,
    })
}

/// The repositories an `installation_repositories` delivery took out of the installation, as
/// `(owner, repo)`.
pub(crate) fn removed_repositories(payload: &Value) -> Vec<(String, String)> {
    payload
        .get("repositories_removed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let (owner, repo) = r.get("full_name")?.as_str()?.split_once('/')?;
            Some((owner.to_owned(), repo.to_owned()))
        })
        .collect()
}

/// A `registry_package` delivery for a published container image.
pub(crate) fn parse_package(payload: &Value, delivery: &str) -> Option<PackagePublished> {
    if s(payload, "/action")? != "published" {
        return None;
    }
    let pkg = payload
        .get("registry_package")
        .or_else(|| payload.get("package"))?;
    let version = pkg.get("package_version")?;
    Some(PackagePublished {
        host: "github".into(),
        installation: payload
            .pointer("/installation/id")
            .map(ToString::to_string)
            .unwrap_or_default(),
        owner: s(pkg, "/owner/login")?.to_owned(),
        package: s(pkg, "/name")?.to_owned(),
        tag: s(version, "/container_metadata/tag/name")
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        digest: s(version, "/container_metadata/tag/digest")
            .or_else(|| s(version, "/version"))
            .filter(|d| d.starts_with("sha256:"))
            .map(str::to_owned),
        delivery: delivery.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use ever_one_vcs_api::PullRequestAction;
    use serde_json::Value;

    use super::{parse_any_push, parse_comment, parse_package, parse_pull_request};

    fn fixture(name: &str) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join(name);
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// A-H08-1: a branch push keeps `Push` exactly and adds the details; a tag push is a tag.
    #[test]
    fn pushes_carry_their_details_and_tags_are_tags() {
        let (push, details) = parse_any_push(&fixture("push-branch.json"), "d1").unwrap();
        assert_eq!(push.git_ref, "refs/heads/main");
        assert_eq!((push.owner.as_str(), push.repo.as_str()), ("acme", "shop"));
        assert_eq!(push.installation, "42");
        assert_eq!(details.repo_id.as_deref(), Some("1296269"));
        assert_eq!(
            details.head_message.as_deref(),
            Some("fix: the cart [skip ci]")
        );
        assert!(!details.files_truncated);
        assert_eq!(push.files.modified, ["apps/web/cart.ts"]);
        let (tag, _) = parse_any_push(&fixture("push-tag.json"), "d2").unwrap();
        assert_eq!(tag.git_ref, "refs/tags/v1.2.0");
        // Known-good control: the branch-only parser the Zero watch uses still refuses the tag.
        assert!(crate::parse_push(&fixture("push-tag.json"), "d2").is_none());
        assert!(crate::parse_push(&fixture("push-branch.json"), "d1").is_some());
    }

    /// A-H08-12 (GitHub): pull requests normalise, with `from_fork` right for the same repository
    /// and for a fork.
    #[test]
    fn pull_requests_normalise() {
        let same = parse_pull_request(&fixture("pull-request-same.json"), "d3").unwrap();
        assert_eq!(same.action, PullRequestAction::Opened);
        assert!(!same.from_fork);
        assert_eq!(same.number, 7);
        assert_eq!(same.head_ref, "feature/cart");
        assert_eq!(same.base_ref, "main");
        assert_eq!(same.labels, ["preview"]);
        assert_eq!(same.repo_external_id.as_deref(), Some("1296269"));
        let fork = parse_pull_request(&fixture("pull-request-fork.json"), "d4").unwrap();
        assert!(fork.from_fork);
        assert_eq!(fork.action, PullRequestAction::Updated);
        assert_eq!(fork.head_repo, "mallory/shop");
        assert_eq!(fork.author_association.as_deref(), Some("CONTRIBUTOR"));
        let mut merged = fixture("pull-request-same.json");
        merged["action"] = "closed".into();
        merged["pull_request"]["merged"] = true.into();
        assert_eq!(
            parse_pull_request(&merged, "d5").unwrap().action,
            PullRequestAction::Merged
        );
        merged["pull_request"]["merged"] = false.into();
        assert_eq!(
            parse_pull_request(&merged, "d6").unwrap().action,
            PullRequestAction::Closed
        );
        merged["action"] = "assigned".into();
        assert!(
            parse_pull_request(&merged, "d7").is_none(),
            "not an action routing cares about"
        );
    }

    /// Spec H12: a `/ever …` comment on a pull request is `commented`, with its writer and
    /// without a head; any other comment, an issue's, or an edit is nothing.
    #[test]
    fn ever_comments_on_pull_requests_normalise() {
        let c = parse_comment(&fixture("issue-comment.json"), "d8").unwrap();
        assert_eq!(c.action, PullRequestAction::Commented);
        assert_eq!(c.number, 43);
        assert_eq!(c.author_login, "mallory");
        let comment = c.comment.unwrap();
        assert_eq!(
            (comment.login.as_str(), comment.body.as_str()),
            ("octo", "/ever preview")
        );
        assert!(c.head_sha.is_empty(), "read from the host");
        assert_eq!(c.installation, "42");
        let mut other = fixture("issue-comment.json");
        other["comment"]["body"] = "looks good, /ever preview please".into();
        assert!(parse_comment(&other, "d9").is_none());
        let mut edited = fixture("issue-comment.json");
        edited["action"] = "edited".into();
        assert!(parse_comment(&edited, "d10").is_none());
        let mut issue = fixture("issue-comment.json");
        issue["issue"]
            .as_object_mut()
            .unwrap()
            .remove("pull_request");
        assert!(parse_comment(&issue, "d11").is_none(), "an issue");
    }

    #[test]
    fn removed_repositories_are_named() {
        let payload = serde_json::json!({ "action": "removed", "installation": { "id": 42 },
            "repositories_added": [],
            "repositories_removed": [{ "full_name": "acme/shop" }, { "name": "broken" }] });
        assert_eq!(
            super::removed_repositories(&payload),
            [("acme".to_owned(), "shop".to_owned())]
        );
        assert!(super::removed_repositories(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn published_packages_normalise() {
        let p = parse_package(&fixture("registry-package.json"), "d8").unwrap();
        assert_eq!((p.owner.as_str(), p.package.as_str()), ("acme", "api"));
        assert_eq!(p.tag.as_deref(), Some("1.4.0"));
        assert_eq!(p.digest.as_deref().map(str::len), Some(71));
        let mut updated = fixture("registry-package.json");
        updated["action"] = "updated".into();
        assert!(parse_package(&updated, "d9").is_none());
    }
}
