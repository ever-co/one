//! One commit's App document (spec 089 / H68 decisions 5 and 6): read at the commit, checked,
//! stored once, and then a commit status and, when it has errors, a notice. The consumer of
//! `source.changed`, the push gate and the follower of releases all settle a commit; whichever
//! stores it first speaks. None of them puts it in force here: the release that runs does
//! ([`store::follow`]).

use ever_one_app_document::{AppIssueCode, AppIssueLevel, Code, OneCode, Read};
use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_vcs_api::{CommitState, CommitStatus};
use serde_json::{Value, json};

use crate::Deps;
use crate::store::{self, Found, Key, State};

/// Where the document is, from the repository's root (decision 7: it wins over the others).
pub(crate) const PATH: &str = ".works/works.yml";

/// The files that describe an app without a document, which it wins over (decision 7).
const BESIDE: &[&str] = &[
    "ever-app.json",
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// The commit status's context.
pub(crate) const CONTEXT: &str = "ever/app-document";

/// The longest description a host keeps.
const DESCRIPTION_MAX: usize = 140;

/// The event of a document put in force (audit, decision 58).
const IN_FORCE: &str = "app_document.in_force";

/// What a read answers when the file cannot be had: no Git source, none configured, a
/// connection whose credential the host refuses (it needs reconnecting) or that may not read, or
/// one the host refuses as it is configured (`Invalid`, matched after the size refusal).
macro_rules! unreadable {
    () => {
        OneError::NotFound(_)
            | OneError::NotConfigured(_)
            | OneError::Conflict(_)
            | OneError::Forbidden(_)
            | OneError::Invalid(_)
    };
}

/// A commit of a resource: pushed to `git_ref`, or named by a deploy (`""`).
#[derive(Debug, Clone)]
pub(crate) struct Push<'a> {
    pub(crate) workspace: WorkspaceId,
    pub(crate) resource: &'a str,
    pub(crate) git_ref: &'a str,
    pub(crate) commit: &'a str,
}

/// What is stored of `push`'s document, reading and storing it the first time: `None` when the
/// commit has none (the app is not described by one; it releases as before).
///
/// # Errors
/// Storage and host failures (the push is tried again).
pub(crate) async fn settle(deps: &Deps, push: &Push<'_>) -> Result<Option<Found>, OneError> {
    let key = Key {
        workspace: push.workspace,
        resource: push.resource,
        git_ref: push.git_ref,
        commit: push.commit,
        path: PATH,
    };
    if let Some(found) = store::stored(&deps.pool, &key).await? {
        return Ok(Some(found));
    }
    let max = u64::try_from(ever_one_yaml::BYTES_MAX + 1).unwrap_or(u64::MAX);
    let found = match deps
        .checkout
        .read_file(push.workspace, push.resource, push.commit, PATH, max)
        .await
    {
        // Bytes that are not UTF-8 are refused at the first one, never read as another text.
        Ok(Some(bytes)) => found(&ever_one_app_document::read_bytes(&bytes)),
        // The host refuses a file past the size asked for, and only that refusal is the reader's.
        Err(e) if ever_one_vcs_api::is_too_large(&e) => too_large(),
        // No document, no Git source to read it from, or a connection that cannot read now (its
        // credential refused, or not configured right): as before this plugin, and the build
        // says what is wrong.
        Ok(None) | Err(unreadable!()) => return Ok(None),
        Err(e) => return Err(e),
    };
    let found = with_beside(found, &beside(deps, push).await?);
    let events = events(push, &found);
    if store::put(&deps.pool, &key, &found, &events)
        .await?
        .is_none()
    {
        // Another reader stored it first: what it stored stands.
        return store::stored(&deps.pool, &key).await;
    }
    let status = status(&found);
    if let Err(e) = deps
        .checkout
        .set_commit_status(push.workspace, push.resource, push.commit, &status)
        .await
    {
        tracing::warn!(resource = push.resource, commit = push.commit, error = %e,
                       "app-document: the commit status was not set");
    }
    Ok(Some(found))
}

/// What a read comes to: without errors (`clean` until a release of its commit runs); a newer
/// version alone is not an error of the document but waits for a person (decision 5).
pub(crate) fn found(read: &Read) -> Found {
    let errors: Vec<_> = read
        .issues
        .iter()
        .filter(|i| i.level == AppIssueLevel::Error)
        .collect();
    let newer = |i: &&ever_one_app_document::Issue| {
        i.code == Code::App(AppIssueCode::NewerVersionNotEffective)
    };
    let state = if read.is_clean() {
        State::Clean
    } else if read.value.is_some() && !errors.is_empty() && errors.iter().all(newer) {
        State::Ignored
    } else {
        State::Errors
    };
    Found {
        hash: read.hash.clone(),
        version: read.version.unwrap_or(0),
        state,
        issues: Value::Array(
            read.issues
                .iter()
                .map(|i| {
                    json!({ "code": i.code, "level": i.level, "path": i.path, "line": i.line,
                            "column": i.column, "message": i.message })
                })
                .collect(),
        ),
    }
}

/// Which of [`BESIDE`] the commit has. Each is asked for with room for no byte, so only whether
/// it is there travels (a host refuses a longer file).
async fn beside(deps: &Deps, push: &Push<'_>) -> Result<Vec<&'static str>, OneError> {
    let mut out = Vec::new();
    for path in BESIDE {
        let answer = deps
            .checkout
            .read_file(push.workspace, push.resource, push.commit, path, 0)
            .await;
        if there(answer)? {
            out.push(*path);
        }
    }
    Ok(out)
}

/// Whether a file asked for with room for no byte is there, from the host's answer: a file past
/// that room is refused by its size, and no other refusal says that it is there.
fn there(answer: Result<Option<Vec<u8>>, OneError>) -> Result<bool, OneError> {
    match answer {
        Ok(found) => Ok(found.is_some()),
        Err(e) if ever_one_vcs_api::is_too_large(&e) => Ok(true),
        Err(unreadable!()) => Ok(false),
        Err(e) => Err(e),
    }
}

/// `found` with the warning `two_documents` when other files describe the app too: it names the
/// one used and the others, after the errors.
pub(crate) fn with_beside(mut found: Found, beside: &[&str]) -> Found {
    if let (false, Some(issues)) = (beside.is_empty(), found.issues.as_array_mut()) {
        let at = issues
            .iter()
            .position(|i| i["level"] != "error")
            .unwrap_or(issues.len());
        issues.insert(
            at,
            json!({ "code": OneCode::TwoDocuments.as_str(), "level": "warning", "path": "",
                    "line": 1, "column": 1, "message": OneCode::TwoDocuments.message(),
                    "used": PATH, "beside": beside }),
        );
    }
    found
}

/// A file the host would not hand over whole: the reader's own refusal.
fn too_large() -> Found {
    Found {
        hash: String::new(),
        version: 0,
        state: State::Errors,
        issues: json!([{ "code": AppIssueCode::FileTooLarge.as_str(), "level": "error", "path": "",
                         "line": 1, "column": 1,
                         "message": format!("The file {}.", ever_one_yaml::Refused::TooLarge) }]),
    }
}

/// Why a commit whose document has errors is not released: the first error's code and place,
/// code first (`yaml_syntax: …`).
pub(crate) fn refusal(commit: &str, found: &Found) -> String {
    let short: String = commit.chars().take(7).collect();
    let first = found
        .issues
        .as_array()
        .and_then(|a| a.iter().find(|i| i["level"] == "error"));
    let Some(i) = first else {
        return format!("errors: the App document of {short} has errors");
    };
    let code = i["code"].as_str().unwrap_or("errors");
    let at = i["path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map_or_else(String::new, |p| format!(" ({p})"));
    format!(
        "{code}: the App document of {short} has errors; the first is at line {}, column {} of \
         {PATH}{at}: {}",
        i["line"].as_u64().unwrap_or(1),
        i["column"].as_u64().unwrap_or(1),
        i["message"].as_str().unwrap_or_default(),
    )
}

/// Why a commit whose document states a newer version waits: a person accepts it first.
pub(crate) fn waits(commit: &str, found: &Found) -> String {
    let short: String = commit.chars().take(7).collect();
    format!(
        "{}: the App document of {short} states version {}, newer than this reader knows; a \
         person accepts it with app-document.accept, and then it is released",
        AppIssueCode::NewerVersionNotEffective.as_str(),
        found.version,
    )
}

/// The first error's code, place and sentence, if any.
fn first_error(found: &Found) -> Option<(&str, &str, &str)> {
    found.issues.as_array()?.iter().find_map(|i| {
        (i["level"] == "error").then(|| {
            (
                i["code"].as_str().unwrap_or_default(),
                i["path"].as_str().unwrap_or_default(),
                i["message"].as_str().unwrap_or_default(),
            )
        })
    })
}

/// The commit status a document gives its commit.
pub(crate) fn status(found: &Found) -> CommitStatus {
    let (state, description) = match found.state {
        State::InForce | State::Superseded | State::Clean | State::Accepted => (
            CommitState::Success,
            "The App document has no errors.".to_owned(),
        ),
        State::Ignored => (
            CommitState::Pending,
            first_error(found).map_or_else(String::new, |(_, _, m)| m.to_owned()),
        ),
        State::Errors => (
            CommitState::Failure,
            first_error(found).map_or_else(String::new, |(code, path, m)| {
                if path.is_empty() {
                    format!("{code}: {m}")
                } else {
                    format!("{code} at {path}: {m}")
                }
            }),
        ),
    };
    CommitStatus {
        context: CONTEXT.to_owned(),
        state,
        target_url: None,
        description: description.chars().take(DESCRIPTION_MAX).collect(),
    }
}

/// The topic of a workspace's documents: ids only.
fn topic(workspace: WorkspaceId) -> String {
    format!("app-document:{workspace}")
}

/// The facts of `push`'s document: ids, its hash and its version.
fn facts(push: &Push<'_>, hash: &str, version: u32) -> Value {
    json!({
        "workspace_id": push.workspace.to_string(),
        "resource_id": push.resource,
        "ref": push.git_ref,
        "commit": push.commit,
        "commit_short": push.commit.chars().take(7).collect::<String>(),
        "path": PATH,
        "hash": hash,
        "spec_version": version,
    })
}

/// The document of `push` is in force: its commit runs (audit, decision 58).
pub(crate) fn in_force(push: &Push<'_>, hash: &str, version: u32) -> PendingEvent {
    PendingEvent::new(topic(push.workspace), IN_FORCE, facts(push, hash, version))
}

/// What is said of a document read: the notice of errors, or that it waits for a person.
fn events(push: &Push<'_>, found: &Found) -> Vec<PendingEvent> {
    let mut data = facts(push, &found.hash, found.version);
    let kind = match found.state {
        State::Errors => {
            let errors = found
                .issues
                .as_array()
                .map_or(0, |a| a.iter().filter(|i| i["level"] == "error").count());
            if let (Some(d), Some((code, place, _))) = (data.as_object_mut(), first_error(found)) {
                d.insert("code".into(), json!(code));
                d.insert("place".into(), json!(place));
                d.insert("count".into(), json!(errors));
            }
            crate::notices::ERRORS
        }
        State::Ignored => "app_document.ignored",
        State::Clean | State::Superseded | State::InForce | State::Accepted => return Vec::new(),
    };
    vec![PendingEvent::new(topic(push.workspace), kind, data)]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_vcs_api::CommitState;

    use super::{Push, State, events, found, in_force, refusal, status, there, waits, with_beside};

    #[test]
    fn a_push_comes_to_one_state() {
        let good = found(&ever_one_app_document::read(
            "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n",
        ));
        assert_eq!(good.state, State::Clean, "in force only once released");
        assert_eq!(status(&good).state, CommitState::Success);

        let bad = found(&ever_one_app_document::read(
            "kind: app\nname: shop\nspec: [\n",
        ));
        assert_eq!(bad.state, State::Errors);
        let said = status(&bad);
        assert_eq!(said.state, CommitState::Failure);
        assert!(said.description.starts_with("yaml_syntax"), "{said:?}");
        assert!(said.description.chars().count() <= 140);

        let newer = found(&ever_one_app_document::read(
            "kind: app\nname: shop\nspec:\n  appSpecVersion: 3\n",
        ));
        assert_eq!(newer.state, State::Ignored);
        assert_eq!(newer.version, 3);
        assert_eq!(status(&newer).state, CommitState::Pending);

        let v1 = found(&ever_one_app_document::read(
            "kind: app\nname: notes\nspec:\n  appSpecVersion: 1\n",
        ));
        assert_eq!((v1.state, v1.version), (State::Clean, 1));

        let not_text = found(&ever_one_app_document::read_bytes(
            b"kind: app\nname: \xff\n",
        ));
        assert_eq!(not_text.state, State::Errors);
        let first = &not_text.issues[0];
        assert_eq!(first["code"], "yaml_syntax");
        assert_eq!(
            (first["line"].as_u64(), first["column"].as_u64()),
            (Some(2), Some(7))
        );
        assert!(status(&not_text).description.starts_with("yaml_syntax: "));
    }

    #[test]
    fn a_read_says_nothing_is_in_force_and_a_refusal_names_the_first_error() {
        let push = Push {
            workspace: WorkspaceId::new(),
            resource: "res_1",
            git_ref: "refs/heads/main",
            commit: "0123456789abcdef",
        };
        let good = found(&ever_one_app_document::read(
            "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n",
        ));
        assert!(events(&push, &good).is_empty(), "read, not what runs");
        let said = in_force(&push, &good.hash, good.version);
        assert_eq!(said.event_type, "app_document.in_force");
        assert_eq!(said.data["commit_short"], "0123456");
        assert_eq!(said.data["hash"], good.hash.as_str());

        let bad = found(&ever_one_app_document::read(
            "kind: app\nname: shop\nspec: [\n",
        ));
        let why = refusal(push.commit, &bad);
        assert!(
            why.starts_with("yaml_syntax: the App document of 0123456"),
            "{why}"
        );
        assert!(why.contains("the first is at line "), "{why}");
        let newer = found(&ever_one_app_document::read(
            "kind: app\nname: shop\nspec:\n  appSpecVersion: 3\n",
        ));
        let why = waits(push.commit, &newer);
        assert!(why.starts_with("newer_version_not_effective: "), "{why}");
        assert!(why.contains("app-document.accept"), "{why}");
    }

    #[test]
    fn other_files_beside_it_are_a_warning_naming_the_one_used() {
        let two = with_beside(
            found(&ever_one_app_document::read(
                "kind: app\nname: shop\nspec: [\n",
            )),
            &["ever-app.json"],
        );
        let issues = two.issues.as_array().unwrap();
        assert_eq!(issues[0]["code"], "yaml_syntax");
        assert_eq!(issues[1]["code"], "two_documents");
        assert_eq!(issues[1]["used"], ".works/works.yml");
        assert_eq!(issues[1]["beside"][0], "ever-app.json");
        let alone = with_beside(two.clone(), &[]);
        assert_eq!(alone.issues, two.issues);
    }

    #[test]
    fn only_the_size_refusal_says_a_file_beside_it_is_there() {
        assert!(there(Ok(Some(Vec::new()))).unwrap());
        assert!(!there(Ok(None)).unwrap());
        assert!(there(Err(ever_one_vcs_api::too_large(Some(2), 0))).unwrap());
        let not_configured = OneError::invalid("a GitLab connection is a token or none");
        assert!(!there(Err(not_configured)).unwrap());
        assert!(there(Err(OneError::internal("the host failed"))).is_err());
    }
}
