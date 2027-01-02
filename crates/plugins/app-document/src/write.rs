//! Writing the App document (spec 089 / H68 decision 29, T16): one change of a value goes into
//! Git safely, or into the document One keeps for an app without a repository ([`crate::kept`]).
//!
//! [`write`] reads the document at the commit the person read it at, to know the value they
//! changed, and makes the change on the text at the branch's head (`patch`, decisions 27 and 28):
//! when the file changed meanwhile the patch is made again on the new text, and when the same
//! value changed the person is asked to choose (`moved`). The change is one commit whose parent is
//! the head the text was read at: a branch that moved since refuses it, and the change is made
//! again on the new head, at most three times. A branch that refuses the commit without moving is
//! protected, and the change goes to a new branch and a pull request, as it does when the person
//! asks for one. Nothing is ever pushed by force: no call of [`Repository`] can.

use async_trait::async_trait;
use ever_one_app_document::{Change, PatchRefused, patch, read};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_vcs_api::{ChangeRequest, FileChange, ReadCx, RepoLocator, RepoRef, WriteCx};
use serde_json::Value;

use crate::Deps;
use crate::settle::PATH;

/// How many times a change is made again on a branch that moved meanwhile.
const TRIES: usize = 3;

/// Where a document is written: a branch of a repository through H08, or the versions One keeps.
/// No call moves a branch anywhere but forward from the commit it names.
#[async_trait]
pub(crate) trait Repository: Send + Sync {
    /// The commit (or version) the document stands at now.
    async fn head(&self) -> Result<String, OneError>;

    /// The document's text at `at`; `None` when there is none there.
    async fn text_at(&self, at: &str) -> Result<Option<String>, OneError>;

    /// `text` as the document, one commit whose parent is `parent`; answers the commit.
    /// [`OneError::Conflict`] (or [`OneError::Forbidden`]) when the head is no longer `parent`,
    /// or when the branch takes no commit (it is protected).
    async fn commit(&self, parent: &str, text: &str, message: &str) -> Result<String, OneError>;

    /// `text` as the document, one commit on a new branch `name` from `parent`, and a pull request
    /// from it into the branch.
    async fn propose(
        &self,
        name: &str,
        parent: &str,
        text: &str,
        message: &str,
    ) -> Result<Proposed, OneError>;
}

/// A pull request [`Repository::propose`] opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proposed {
    /// The commit on its branch.
    pub(crate) commit: String,
    /// The pull request.
    pub(crate) change: ChangeRequest,
}

/// One change a person asks for.
pub(crate) struct Asked<'a> {
    /// The value's place, a JSON Pointer.
    pub(crate) path: &'a str,
    /// What it becomes; `None` takes it out.
    pub(crate) value: Option<&'a Value>,
    /// The commit (or version) the person read the document at.
    pub(crate) based_on: &'a str,
    /// A pull request even when the branch takes the commit.
    pub(crate) pull_request: bool,
    /// The commit's message, which names the person.
    pub(crate) message: String,
}

/// What became of a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Written {
    /// Nothing to write: the document says it already.
    Unchanged {
        /// The commit (or version) that says it.
        at: String,
    },
    /// One commit on the branch (or the next version of a document kept in One).
    Committed {
        /// The new commit.
        commit: String,
        /// The head it was made on.
        parent: String,
    },
    /// A new branch with one commit, and a pull request from it.
    Proposed {
        /// The branch.
        branch: String,
        /// Its commit.
        commit: String,
        /// The pull request.
        change: ChangeRequest,
    },
}

/// Writes `asked` into `repo`'s document (decision 29).
///
/// # Errors
/// `moved` (a conflict) when the same value changed since the person read it; the refusals of
/// `patch` (`aliased_value`, `other_data_changed`, …); a branch that kept moving; the host's.
pub(crate) async fn write(repo: &dyn Repository, asked: &Asked<'_>) -> Result<Written, OneError> {
    let base = repo.text_at(asked.based_on).await?.ok_or_else(|| {
        OneError::not_found(format!("an App document at {}", short(asked.based_on)))
    })?;
    let was = read(&base)
        .value
        .ok_or_else(|| {
            OneError::invalid(format!(
                "{}: the document at {} is refused when read, so the value changed is not known",
                PatchRefused::Unreadable.as_str(),
                short(asked.based_on)
            ))
        })?
        .pointer(asked.path)
        .cloned()
        .unwrap_or(Value::Null);
    let change = Change {
        path: asked.path.to_owned(),
        value: asked.value.cloned(),
        was: Some(was),
    };
    let mut head = repo.head().await?;
    for _ in 0..TRIES {
        let text = if head == asked.based_on {
            base.clone()
        } else {
            repo.text_at(&head).await?.ok_or_else(|| {
                OneError::conflict(format!(
                    "the App document was taken out at {}",
                    short(&head)
                ))
            })?
        };
        let written = match patch(&text, &change) {
            Ok(written) => written,
            // Someone else made the same change: there is nothing left to choose.
            Err(PatchRefused::Moved) if says(&text, asked) => {
                return Ok(Written::Unchanged { at: head });
            }
            Err(refused) => return Err(refusal(refused, asked, &head, &text)),
        };
        if written == text {
            return Ok(Written::Unchanged { at: head });
        }
        if asked.pull_request {
            return proposed(repo, asked, &head, &written).await;
        }
        match repo.commit(&head, &written, &asked.message).await {
            Ok(commit) => {
                return Ok(Written::Committed {
                    commit,
                    parent: head,
                });
            }
            Err(refused @ (OneError::Conflict(_) | OneError::Forbidden(_))) => {
                let now = repo.head().await?;
                if now == head {
                    // Refused where it stands: the branch is protected. When the pull request
                    // is refused too (a token that opens none, say), the branch's own refusal is
                    // the answer: it says what happened.
                    return match proposed(repo, asked, &head, &written).await {
                        Err(again) => {
                            tracing::warn!(path = asked.path, error = %again,
                                "app-document: the pull request after a refused commit was refused too");
                            Err(refused)
                        }
                        done => done,
                    };
                }
                head = now;
            }
            Err(e) => return Err(e),
        }
    }
    Err(OneError::conflict(format!(
        "the branch moved {TRIES} times while the change was written: try again"
    )))
}

/// The change on a new branch from `head`, and a pull request from it.
async fn proposed(
    repo: &dyn Repository,
    asked: &Asked<'_>,
    head: &str,
    written: &str,
) -> Result<Written, OneError> {
    let mark: String = read(written).hash.chars().take(8).collect();
    let branch = format!("ever/app-document-{}-{mark}", short(head));
    let done = repo.propose(&branch, head, written, &asked.message).await?;
    Ok(Written::Proposed {
        branch,
        commit: done.commit,
        change: done.change,
    })
}

/// Whether `text` says already what `asked` asks for.
fn says(text: &str, asked: &Asked<'_>) -> bool {
    read(text)
        .value
        .as_ref()
        .and_then(|value| value.pointer(asked.path))
        == asked.value
}

/// A refusal of `patch` as the person reads it, with its code first.
fn refusal(refused: PatchRefused, asked: &Asked<'_>, head: &str, text: &str) -> OneError {
    let code = refused.as_str();
    match refused {
        PatchRefused::Moved => {
            let now = read(text)
                .value
                .and_then(|value| value.pointer(asked.path).cloned())
                .map_or_else(|| "absent".to_owned(), |value| shown(&value));
            OneError::conflict(format!(
                "{code}: `{}` changed since {} (at {} it is {now}): read the document again and choose",
                asked.path,
                short(asked.based_on),
                short(head)
            ))
        }
        PatchRefused::OtherDataChanged | PatchRefused::NoPlace => {
            let wanted = asked.value.map_or_else(
                || "taken out".to_owned(),
                |value| format!("set to {}", shown(value)),
            );
            OneError::invalid(format!(
                "{code}: {refused} Make the change by hand: `{}` {wanted}.",
                asked.path
            ))
        }
        _ => OneError::invalid(format!("{code}: {refused}")),
    }
}

/// A value as a message shows it: its JSON, cut after 120 characters.
fn shown(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 120 {
        let cut: String = text.chars().take(120).collect();
        format!("{cut}…")
    } else {
        text
    }
}

/// A commit as a message names it.
fn short(commit: &str) -> String {
    commit.chars().take(12).collect()
}

/// The message of the commit `asked` makes, naming the person who asked (an account id; the
/// commit itself is made through the binding's connection, decision 29).
pub(crate) fn message(path: &str, value: Option<&Value>, by: Option<&str>) -> String {
    let what = if value.is_some() { "Set" } else { "Remove" };
    let by = by.unwrap_or("Ever One");
    format!(
        "{what} `{path}` in the App document\n\nChanged in Ever One by {by}: one value, the rest of `{PATH}` as it was."
    )
}

/// The connection of `resource`'s Git source; `None` when it has none (its document is kept in
/// One).
///
/// # Errors
/// [`OneError::NotFound`] for a resource not in `workspace`; a Git source without a connection.
pub(crate) async fn connection_of(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<Option<String>, OneError> {
    let snapshot = deps
        .specs
        .get(resource)
        .await?
        .filter(|r| r.workspace == workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found(format!("resource {resource}")))?;
    let Some(source) = snapshot
        .spec
        .get(ever_one_resources_api::source::FIELD)
        .filter(|s| s.get("kind").and_then(Value::as_str) == Some("git"))
    else {
        return Ok(None);
    };
    source
        .get("connection")
        .and_then(Value::as_str)
        .map(|c| Some(c.to_owned()))
        .ok_or_else(|| OneError::invalid("the Git source names no connection to write through"))
}

/// A resource's repository through H08's `RepoWriter`: the branch its source follows, through
/// its binding's connection (the credential never leaves `sources`).
pub(crate) struct Bound<'a> {
    deps: &'a Deps,
    cx: WriteCx,
    repo: RepoRef,
    branch: String,
}

impl<'a> Bound<'a> {
    /// `resource`'s repository and branch, read through `connection`.
    ///
    /// # Errors
    /// A source that follows a tag or a commit (no branch to write to); the repository not found
    /// through the connection; the host's.
    pub(crate) async fn of(
        deps: &'a Deps,
        principal: &Principal,
        workspace: WorkspaceId,
        resource: &str,
        connection: String,
    ) -> Result<Self, OneError> {
        let spec = deps.checkout.checkout(workspace, resource, None).await?;
        let branch = spec
            .git_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| {
                OneError::invalid(format!(
                    "the source follows `{}`, not a branch: a change has no branch to go to",
                    spec.git_ref
                ))
            })?
            .to_owned();
        // The repository by its clone address (each host knows its own), through the binding's
        // connection, as `builds.eject` finds it.
        let cx = ReadCx {
            workspace,
            principal: principal.clone(),
        };
        let located = deps
            .reader
            .locate(
                &cx,
                &RepoLocator {
                    address: spec.credential.url.clone(),
                    host: None,
                    connection: Some(connection.clone()),
                },
            )
            .await?
            .ok_or_else(|| {
                OneError::not_found(format!("repository {}", spec.credential.repository))
            })?;
        Ok(Self {
            deps,
            cx: WriteCx {
                workspace,
                connection: located.connection.unwrap_or(connection),
            },
            repo: located.repo,
            branch,
        })
    }

    /// The branch it writes to.
    pub(crate) fn branch(&self) -> &str {
        &self.branch
    }
}

/// The document's file with `text`.
fn document(text: &str) -> FileChange {
    FileChange {
        path: PATH.to_owned(),
        content: Some(text.to_owned()),
    }
}

#[async_trait]
impl Repository for Bound<'_> {
    async fn head(&self) -> Result<String, OneError> {
        self.deps
            .writer
            .provider()?
            .resolve_ref(&self.cx, &self.repo, &self.branch)
            .await?
            .ok_or_else(|| OneError::not_found(format!("the branch `{}`", self.branch)))
    }

    async fn text_at(&self, at: &str) -> Result<Option<String>, OneError> {
        let max = u64::try_from(ever_one_yaml::BYTES_MAX + 1).unwrap_or(u64::MAX);
        let bytes = match self
            .deps
            .writer
            .provider()?
            .blob(&self.cx, &self.repo, at, PATH, max)
            .await
        {
            Err(e) if ever_one_vcs_api::is_too_large(&e) => {
                return Err(OneError::invalid(format!(
                    "{}: {}",
                    PatchRefused::TooLarge.as_str(),
                    PatchRefused::TooLarge
                )));
            }
            other => other?,
        };
        bytes
            .map(|bytes| {
                String::from_utf8(bytes).map_err(|_| {
                    OneError::invalid(format!("the App document at {} is not UTF-8", short(at)))
                })
            })
            .transpose()
    }

    async fn commit(&self, parent: &str, text: &str, message: &str) -> Result<String, OneError> {
        self.deps
            .writer
            .provider()?
            .commit_files(
                &self.cx,
                &self.repo,
                &self.branch,
                parent,
                &[document(text)],
                message,
            )
            .await
    }

    async fn propose(
        &self,
        name: &str,
        parent: &str,
        text: &str,
        message: &str,
    ) -> Result<Proposed, OneError> {
        let writer = self.deps.writer.provider()?;
        writer
            .create_branch(&self.cx, &self.repo, name, parent)
            .await
            .map_err(|e| match e {
                OneError::Conflict(_) => OneError::conflict(format!(
                    "the branch `{name}` exists already: the same change waits in its pull request"
                )),
                other => other,
            })?;
        let commit = writer
            .commit_files(
                &self.cx,
                &self.repo,
                name,
                parent,
                &[document(text)],
                message,
            )
            .await?;
        let (title, rest) = message.split_once('\n').unwrap_or((message, ""));
        let body = format!(
            "{}\n\nEver One opened this pull request because `{}` takes no commit from it, or the person asked for one.",
            rest.trim(),
            self.branch
        );
        let change = writer
            .open_change_request(&self.cx, &self.repo, name, &self.branch, title, &body)
            .await?;
        Ok(Proposed { commit, change })
    }
}

#[cfg(test)]
mod tests {
    //! A-H68-15 on a host in memory that behaves as H08's contract says: a commit names its
    //! parent and a branch that moved past it refuses it; a protected branch refuses every commit
    //! without moving. Every call is recorded, with the head the branch had: none moves a branch
    //! but forward.

    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    const TEXT: &str = "# The shop\nkind: app\nname: shop   # never renamed\nspec:\n  appSpecVersion: 2\n  build:\n    command: npm run build   # one command\n";

    /// How the branch refuses a commit that it does not take.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Guard {
        Open,
        /// As GitHub's 422 on a protected branch: a conflict, and the branch did not move.
        Conflict,
        /// As GitLab's protected default branch: forbidden.
        Forbidden,
    }

    struct State {
        commits: BTreeMap<String, String>,
        branches: BTreeMap<String, String>,
        guard: Guard,
        /// A commit someone else makes on `main` just before the next one is asked.
        before_next: Option<String>,
        /// The token opens no pull request either.
        no_pulls: bool,
        calls: Vec<String>,
        pulls: Vec<(String, String)>,
    }

    struct Host(Mutex<State>);

    impl Host {
        fn new(text: &str, guard: Guard) -> Self {
            let state = State {
                commits: BTreeMap::from([("c0".to_owned(), text.to_owned())]),
                branches: BTreeMap::from([("main".to_owned(), "c0".to_owned())]),
                guard,
                before_next: None,
                no_pulls: false,
                calls: Vec::new(),
                pulls: Vec::new(),
            };
            Self(Mutex::new(state))
        }

        fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }

        fn main(&self) -> String {
            self.with(|s| s.commits[&s.branches["main"]].clone())
        }

        fn calls(&self) -> Vec<String> {
            self.with(|s| s.calls.clone())
        }
    }

    impl State {
        /// A commit of `text` on `branch` after its head, which must be `parent`.
        fn advance(&mut self, branch: &str, parent: &str, text: &str) -> Result<String, OneError> {
            let head = self.branches.get(branch).cloned().unwrap_or_default();
            self.calls
                .push(format!("commit {branch} on {parent} (head {head})"));
            if head != parent {
                return Err(OneError::conflict(format!("{branch} moved past {parent}")));
            }
            let sha = format!("c{}", self.commits.len());
            self.commits.insert(sha.clone(), text.to_owned());
            self.branches.insert(branch.to_owned(), sha.clone());
            Ok(sha)
        }
    }

    #[async_trait]
    impl Repository for Host {
        async fn head(&self) -> Result<String, OneError> {
            Ok(self.with(|s| s.branches["main"].clone()))
        }

        async fn text_at(&self, at: &str) -> Result<Option<String>, OneError> {
            Ok(self.with(|s| s.commits.get(at).cloned()))
        }

        async fn commit(
            &self,
            parent: &str,
            text: &str,
            _message: &str,
        ) -> Result<String, OneError> {
            self.with(|s| {
                if let Some(other) = s.before_next.take() {
                    let head = s.branches["main"].clone();
                    s.advance("main", &head, &other)?;
                }
                match s.guard {
                    Guard::Open => s.advance("main", parent, text),
                    Guard::Conflict => {
                        s.calls.push(format!("commit main on {parent}: refused"));
                        Err(OneError::conflict(
                            "Protected branch update failed for main",
                        ))
                    }
                    Guard::Forbidden => {
                        s.calls.push(format!("commit main on {parent}: refused"));
                        Err(OneError::forbidden("you are not allowed to push to main"))
                    }
                }
            })
        }

        async fn propose(
            &self,
            name: &str,
            parent: &str,
            text: &str,
            _message: &str,
        ) -> Result<Proposed, OneError> {
            self.with(|s| {
                if s.no_pulls {
                    s.calls.push(format!("branch {name} at {parent}: refused"));
                    return Err(OneError::forbidden(
                        "Resource not accessible by integration",
                    ));
                }
                if s.branches.contains_key(name) {
                    return Err(OneError::conflict(format!("branch {name} exists")));
                }
                s.calls.push(format!("branch {name} at {parent}"));
                s.branches.insert(name.to_owned(), parent.to_owned());
                let commit = s.advance(name, parent, text)?;
                s.calls.push(format!("pull request {name} into main"));
                s.pulls.push((name.to_owned(), "main".to_owned()));
                Ok(Proposed {
                    commit,
                    change: ChangeRequest {
                        number: u64::try_from(s.pulls.len()).unwrap(),
                        url: format!("https://host/pull/{}", s.pulls.len()),
                    },
                })
            })
        }
    }

    fn asked<'a>(path: &'a str, value: Option<&'a Value>, based_on: &'a str) -> Asked<'a> {
        Asked {
            path,
            value,
            based_on,
            pull_request: false,
            message: message(path, value, Some("acc_1")),
        }
    }

    /// Nothing was pushed by force: every call is a commit on a named parent, a new branch or a
    /// pull request, and each commit the host took was made on the head its branch had.
    fn only_forward(host: &Host) {
        for call in host.calls() {
            let known = ["commit ", "branch ", "pull request "]
                .iter()
                .any(|kind| call.starts_with(kind));
            assert!(known, "{call}");
        }
        host.with(|s| {
            for (branch, head) in &s.branches {
                assert!(s.commits.contains_key(head), "{branch} at {head}");
            }
        });
    }

    #[tokio::test]
    async fn a_value_is_one_commit_and_the_rest_of_the_text_stays() {
        let host = Host::new(TEXT, Guard::Open);
        let value = json!("pnpm build");
        let written = write(&host, &asked("/spec/build/command", Some(&value), "c0"))
            .await
            .unwrap();
        assert_eq!(
            written,
            Written::Committed {
                commit: "c1".into(),
                parent: "c0".into()
            }
        );
        assert_eq!(
            host.main(),
            TEXT.replace("npm run build   #", "pnpm build   #")
        );
        assert_eq!(host.calls(), ["commit main on c0 (head c0)"]);
    }

    #[tokio::test]
    async fn two_people_change_different_values_at_once_and_both_commits_are_there() {
        let host = Host::new(TEXT, Guard::Open);
        // The other person's change lands between this one's read and its commit.
        let theirs = TEXT.replace("name: shop ", "name: store");
        host.with(|s| s.before_next = Some(theirs));
        let value = json!("pnpm build");
        let written = write(&host, &asked("/spec/build/command", Some(&value), "c0"))
            .await
            .unwrap();
        assert_eq!(
            written,
            Written::Committed {
                commit: "c2".into(),
                parent: "c1".into()
            }
        );
        let main = host.main();
        assert!(main.contains("name: store  # never renamed"), "{main}");
        assert!(
            main.contains("command: pnpm build   # one command"),
            "{main}"
        );
        assert!(main.starts_with("# The shop\n"), "{main}");
        assert_eq!(
            host.calls(),
            [
                "commit main on c0 (head c0)",
                "commit main on c0 (head c1)",
                "commit main on c1 (head c1)",
            ]
        );
        only_forward(&host);
    }

    #[tokio::test]
    async fn the_same_value_changed_meanwhile_asks_the_person() {
        let host = Host::new(TEXT, Guard::Open);
        let first = json!("yarn build");
        write(&host, &asked("/spec/build/command", Some(&first), "c0"))
            .await
            .unwrap();
        // The second person read c0 too.
        let second = json!("pnpm build");
        let refused = write(&host, &asked("/spec/build/command", Some(&second), "c0"))
            .await
            .unwrap_err();
        let OneError::Conflict(why) = refused else {
            panic!("{refused:?}");
        };
        assert!(why.starts_with("moved: `/spec/build/command`"), "{why}");
        assert!(why.contains("\"yarn build\""), "{why}");
        assert!(host.main().contains("command: yarn build"));
        // The same value as the other person's: nothing is left to choose.
        let same = write(&host, &asked("/spec/build/command", Some(&first), "c0"))
            .await
            .unwrap();
        assert_eq!(same, Written::Unchanged { at: "c1".into() });
        assert_eq!(host.calls().len(), 1, "{:?}", host.calls());
    }

    #[tokio::test]
    async fn a_protected_branch_gets_a_pull_request_and_stays_as_it_was() {
        for guard in [Guard::Conflict, Guard::Forbidden] {
            let host = Host::new(TEXT, guard);
            let value = json!("pnpm build");
            let written = write(&host, &asked("/spec/build/command", Some(&value), "c0"))
                .await
                .unwrap();
            let Written::Proposed {
                branch,
                commit,
                change,
            } = written
            else {
                panic!("{written:?}");
            };
            assert!(branch.starts_with("ever/app-document-c0-"), "{branch}");
            assert_eq!(change.number, 1);
            assert_eq!(host.main(), TEXT, "the protected branch is as it was");
            let proposed = host.with(|s| s.commits[&commit].clone());
            assert!(proposed.contains("command: pnpm build   # one command"));
            assert_eq!(
                host.calls(),
                [
                    "commit main on c0: refused".to_owned(),
                    format!("branch {branch} at c0"),
                    format!("commit {branch} on c0 (head c0)"),
                    format!("pull request {branch} into main"),
                ]
            );
            only_forward(&host);
        }
    }

    #[tokio::test]
    async fn a_pull_request_refused_too_answers_the_branch_refusal() {
        for guard in [Guard::Conflict, Guard::Forbidden] {
            let host = Host::new(TEXT, guard);
            host.with(|s| s.no_pulls = true);
            let value = json!("pnpm build");
            let refused = write(&host, &asked("/spec/build/command", Some(&value), "c0"))
                .await
                .unwrap_err();
            match (guard, &refused) {
                (Guard::Conflict, OneError::Conflict(why))
                | (Guard::Forbidden, OneError::Forbidden(why)) => {
                    assert!(
                        why.contains("main") && !why.contains("integration"),
                        "the branch's own refusal: {why}"
                    );
                }
                _ => panic!("{refused:?}"),
            }
            assert_eq!(host.main(), TEXT);
            assert_eq!(
                host.calls(),
                [
                    "commit main on c0: refused".to_owned(),
                    format!(
                        "branch ever/app-document-c0-{} at c0: refused",
                        &read(&TEXT.replace("npm run build   #", "pnpm build   #")).hash[..8]
                    ),
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_pull_request_asked_for_leaves_the_branch_and_comments_stay() {
        let host = Host::new(TEXT, Guard::Open);
        let yes = Value::Bool(true);
        let mut ask = asked("/spec/build/x-cache", Some(&yes), "c0");
        ask.pull_request = true;
        let written = write(&host, &ask).await.unwrap();
        assert!(matches!(written, Written::Proposed { .. }), "{written:?}");
        assert_eq!(host.main(), TEXT);
        let proposed = host.with(|s| s.commits["c1"].clone());
        assert_eq!(
            proposed,
            format!("{TEXT}    x-cache: true\n"),
            "a new key after the last one of its block"
        );
    }

    #[tokio::test]
    async fn a_value_through_an_alias_is_refused_and_nothing_is_committed() {
        let text = "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n  x-defaults: &d\n    retries: 3\n  x-copy: *d\n";
        let host = Host::new(text, Guard::Open);
        let refused = write(&host, &asked("/spec/x-copy/retries", Some(&json!(4)), "c0"))
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, OneError::Invalid(why) if why.starts_with("aliased_value: ")),
            "{refused:?}"
        );
        assert!(host.calls().is_empty());
        // At the anchor it is written, and the alias follows.
        write(
            &host,
            &asked("/spec/x-defaults/retries", Some(&json!(4)), "c0"),
        )
        .await
        .unwrap();
        assert!(host.main().contains("retries: 4"));
    }

    #[tokio::test]
    async fn a_branch_that_keeps_moving_ends_the_tries() {
        struct Moving(Host);
        #[async_trait]
        impl Repository for Moving {
            async fn head(&self) -> Result<String, OneError> {
                self.0.head().await
            }
            async fn text_at(&self, at: &str) -> Result<Option<String>, OneError> {
                self.0.text_at(at).await
            }
            async fn commit(&self, parent: &str, text: &str, m: &str) -> Result<String, OneError> {
                self.0.with(|s| {
                    s.before_next = Some(s.commits[&s.branches["main"]].replace("shop", "shop!"));
                });
                self.0.commit(parent, text, m).await
            }
            async fn propose(
                &self,
                name: &str,
                parent: &str,
                text: &str,
                m: &str,
            ) -> Result<Proposed, OneError> {
                self.0.propose(name, parent, text, m).await
            }
        }
        let host = Moving(Host::new(TEXT, Guard::Open));
        let value = json!("pnpm build");
        let refused = write(&host, &asked("/spec/build/command", Some(&value), "c0"))
            .await
            .unwrap_err();
        assert!(matches!(refused, OneError::Conflict(_)), "{refused:?}");
        assert!(host.0.calls().iter().all(|c| !c.starts_with("branch ")));
    }
}
