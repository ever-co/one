//! Writing the App document (spec 089 / H68 decision 29, T16): one change of a value goes into
//! Git safely, or into the document One keeps for an app without a repository ([`crate::kept`]).
//!
//! [`write`] reads the document at the commit the person read it at, to know the value they
//! changed, and makes the change on the text at the branch's head (`patch`, decisions 27 and 28):
//! when the file changed meanwhile the patch is made again on the new text, and when the same
//! value changed, or another item of a list stands at its place, the person is asked to choose
//! (`moved`). A change that adds an error is refused. The change is one commit whose parent is
//! the head the text was read at: a branch that moved since refuses it, and the change is made
//! again on the new head, at most three times. A branch that refuses the commit without moving is
//! protected, and the change goes to a new branch and a pull request, as it does when the person
//! asks for one. Nothing is ever pushed by force: no call of [`Repository`] can.

use async_trait::async_trait;
use ever_one_app_document::{AppIssueLevel, Change, Issue, PatchRefused, Read, patch, read};
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_vcs_api::{ChangeRequest, FileChange, ReadCx, RepoLocator, RepoRef, WriteCx};
use serde_json::{Value, json};

use crate::Deps;
use crate::settle::PATH;

/// How many times a change is made again on a branch that moved meanwhile.
const TRIES: usize = 3;

/// How many names a change's branch may have: the first, then `-2`, `-3`, … when an earlier change
/// left it.
const BRANCHES: usize = 10;

/// How much of a path a commit's title shows, and its body, in characters.
const TITLE_PATH: usize = 120;
const BODY_PATH: usize = 2000;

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

    /// A new branch `name` at `parent`; [`OneError::Conflict`] when there is one of that name.
    async fn create_branch(&self, name: &str, parent: &str) -> Result<(), OneError>;

    /// `text` as the document, one commit on the new branch `name` at `parent`, and a pull request
    /// from it into the document's branch.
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
/// `moved` (a conflict) when the same value changed since the person read it, or another item of a
/// list stands at its place; the refusals of `patch` (`aliased_value`, `other_data_changed`, …);
/// the error the change would add; a branch that kept moving; the host's.
pub(crate) async fn write(repo: &dyn Repository, asked: &Asked<'_>) -> Result<Written, OneError> {
    let base = repo.text_at(asked.based_on).await?.ok_or_else(|| {
        OneError::not_found(format!("an App document at {}", short(asked.based_on)))
    })?;
    let seen = read(&base).value.ok_or_else(|| {
        OneError::invalid(format!(
            "{}: the document at {} is refused when read, so the value changed is not known",
            PatchRefused::Unreadable.as_str(),
            short(asked.based_on)
        ))
    })?;
    let change = Change {
        path: asked.path.to_owned(),
        value: asked.value.cloned(),
        was: Some(seen.pointer(asked.path).cloned().unwrap_or(Value::Null)),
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
        let now = read(&text);
        if now
            .value
            .as_ref()
            .is_some_and(|now| !same_items(&seen, now, asked.path))
        {
            return Err(OneError::conflict(format!(
                "{}: a list `{}` goes through changed since {}, and another item stands there at {}: read the document again and choose",
                PatchRefused::Moved.as_str(),
                asked.path,
                short(asked.based_on),
                short(&head)
            )));
        }
        let written = match patch(&text, &change) {
            Ok(written) => written,
            // Someone else made the same change: there is nothing left to choose.
            Err(PatchRefused::Moved) if says(&now, asked) => {
                return Ok(Written::Unchanged { at: head });
            }
            Err(refused) => return Err(refusal(refused, asked, &head, &now)),
        };
        if written == text {
            return Ok(Written::Unchanged { at: head });
        }
        let then = read(&written);
        if let Some(added) = added_error(&now, &then, asked) {
            return Err(OneError::invalid(format!(
                "{}: the change would add an error at `{}`, and nothing is written. {}",
                added.code.as_str(),
                added.path,
                added.message
            )));
        }
        if asked.pull_request {
            return proposed(repo, asked, &head, &written, &then.hash).await;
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
                    // the answer: it says what happened. A conflict is passed on: its branch is
                    // the person's to merge or delete.
                    return match proposed(repo, asked, &head, &written, &then.hash).await {
                        Err(taken @ OneError::Conflict(_)) => Err(taken),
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

/// The change on a new branch from `head`, and a pull request from it. The branch is named after
/// both: when an earlier change left one of that name (its pull request was closed, or none was
/// opened), the next free name is taken, never that branch.
async fn proposed(
    repo: &dyn Repository,
    asked: &Asked<'_>,
    head: &str,
    written: &str,
    hash: &str,
) -> Result<Written, OneError> {
    let mark: String = hash.chars().take(8).collect();
    let first = format!("ever/app-document-{}-{mark}", short(head));
    for n in 1..=BRANCHES {
        let branch = if n == 1 {
            first.clone()
        } else {
            format!("{first}-{n}")
        };
        match repo.create_branch(&branch, head).await {
            Ok(()) => {}
            Err(OneError::Conflict(_)) => continue,
            Err(e) => return Err(e),
        }
        let done = repo.propose(&branch, head, written, &asked.message).await?;
        return Ok(Written::Proposed {
            branch,
            commit: done.commit,
            change: done.change,
        });
    }
    Err(OneError::conflict(format!(
        "the branches `{first}` to `{first}-{BRANCHES}` exist already with this change: merge or delete them, then make the change again"
    )))
}

/// Whether `text` says already what `asked` asks for.
fn says(text: &Read, asked: &Asked<'_>) -> bool {
    text.value
        .as_ref()
        .and_then(|value| value.pointer(asked.path))
        == asked.value
}

/// Whether every list `path` goes through holds the same item at its place in `now` as in `was`:
/// an index names a place, and an item taken out or put before moves the others. The value at
/// `path` itself is the patch's to compare.
fn same_items(was: &Value, now: &Value, path: &str) -> bool {
    let (mut was, mut now) = (Some(was), Some(now));
    let mut rest = path;
    while let Some(tail) = rest.strip_prefix('/') {
        let end = tail.find('/').map_or(rest.len(), |at| at + 1);
        let (step, below) = rest.split_at(end);
        let in_list = was.is_some_and(Value::is_array) || now.is_some_and(Value::is_array);
        was = was.and_then(|value| value.pointer(step));
        now = now.and_then(|value| value.pointer(step));
        if in_list && !below.is_empty() && !same_item(was, now, below) {
            return false;
        }
        rest = below;
    }
    true
}

/// Whether two items are the same one: by their names when they have one (the form's lists of
/// named things), else by all they hold; the value at `below` in them is left out.
fn same_item(was: Option<&Value>, now: Option<&Value>, below: &str) -> bool {
    let (Some(was), Some(now)) = (was, now) else {
        return was.is_none() && now.is_none();
    };
    if below != "/name" {
        let names = [was, now].map(|item| item.get("name").and_then(Value::as_str));
        if names.iter().any(Option::is_some) {
            return names[0] == names[1];
        }
    }
    without(was, below) == without(now, below)
}

/// `item` with nothing at `below`.
fn without(item: &Value, below: &str) -> Value {
    let mut item = item.clone();
    let (parent, key) = below.rsplit_once('/').unwrap_or(("", below));
    match item.pointer_mut(parent) {
        Some(Value::Object(fields)) => {
            fields.remove(&key.replace("~1", "/").replace("~0", "~"));
        }
        Some(Value::Array(items)) => {
            if let Some(value) = key.parse::<usize>().ok().and_then(|at| items.get_mut(at)) {
                *value = Value::Null;
            }
        }
        _ => {}
    }
    item
}

/// The first error `then` has and `now` had not. Taking an item out moves the ones after it to
/// other places with their errors, so there an error is new when there are more of its code.
fn added_error<'a>(now: &Read, then: &'a Read, asked: &Asked<'_>) -> Option<&'a Issue> {
    fn errors(read: &Read) -> impl Iterator<Item = &Issue> {
        read.issues
            .iter()
            .filter(|issue| issue.level == AppIssueLevel::Error)
    }
    let of = |read: &Read, added: &Issue| errors(read).filter(|e| e.code == added.code).count();
    errors(then).find(|issue| {
        let had = errors(now).any(|e| e.code == issue.code && e.path == issue.path);
        !had && (asked.value.is_some() || of(then, issue) > of(now, issue))
    })
}

/// A refusal of `patch` as the person reads it, with its code first.
fn refusal(refused: PatchRefused, asked: &Asked<'_>, head: &str, now: &Read) -> OneError {
    let code = refused.as_str();
    match refused {
        PatchRefused::Moved => {
            let now = now
                .value
                .as_ref()
                .and_then(|value| value.pointer(asked.path))
                .map_or_else(|| "absent".to_owned(), shown);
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

/// What in `value`, written at `path`, looks like a secret: a warning for each, with its place and
/// never the value. It is written all the same, as many a long random text is none; in a setting it
/// is an error of the document (`secret_in_document`), and the change is refused.
pub(crate) fn looks_secret(path: &str, value: Option<&Value>) -> Vec<Value> {
    fn texts<'a>(path: String, value: &'a Value, found: &mut Vec<(String, &'a str)>) {
        match value {
            Value::String(text) => found.push((path, text)),
            Value::Array(items) => {
                for (at, item) in items.iter().enumerate() {
                    texts(format!("{path}/{at}"), item, found);
                }
            }
            Value::Object(fields) => {
                for (key, value) in fields {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    texts(format!("{path}/{key}"), value, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    if let Some(value) = value {
        texts(path.to_owned(), value, &mut found);
    }
    found
        .into_iter()
        .filter_map(|(path, text)| {
            let what = ever_one_secrets_api::looks::secret_value(text)?;
            Some(json!({
                "code": "looks_like_a_secret",
                "path": path,
                "message": format!(
                    "This looks like a secret ({what}), and it stands in plain text in the document and its history now. If it is one, take it out, replace it where it was issued, and ask for it with a setting's `prompt`."
                )
            }))
        })
        .collect()
}

/// A value as a message shows it: its JSON, cut after 120 characters.
fn shown(value: &Value) -> String {
    cut(&value.to_string(), 120)
}

/// `text`, cut after `max` characters.
fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// A commit as a message names it.
fn short(commit: &str) -> String {
    commit.chars().take(12).collect()
}

/// The message of the commit `asked` makes, naming the person who asked (an account id; the
/// commit itself is made through the binding's connection, decision 29). Its first line is the
/// title of the pull request too: a long path is cut there and stands in the body.
pub(crate) fn message(path: &str, value: Option<&Value>, by: Option<&str>) -> String {
    let what = if value.is_some() { "Set" } else { "Remove" };
    let by = by.unwrap_or("Ever One");
    let path = one_line(path);
    let title = cut(&path, TITLE_PATH);
    let whole = if title == path {
        String::new()
    } else {
        format!("\n\nIts path: `{}`", cut(&path, BODY_PATH))
    };
    format!(
        "{what} `{title}` in the App document\n\nChanged in Ever One by {by}: one value, the rest of `{PATH}` as it was.{whole}"
    )
}

/// `path` as one line between backticks: what would end the line or the quote is escaped as in
/// JSON, so that no path writes a line of its own into a commit's message.
fn one_line(path: &str) -> String {
    let json = Value::from(path).to_string();
    json[1..json.len() - 1]
        .chars()
        .map(|c| {
            if c == '`' || c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                format!("\\u{:04x}", u32::from(c))
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Whether `at` is the full id of a commit. A branch or a short id would be read as what it names
/// now, not as what the person saw.
pub(crate) fn is_commit(at: &str) -> bool {
    matches!(at.len(), 40 | 64) && at.bytes().all(|b| b.is_ascii_hexdigit())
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

    async fn create_branch(&self, name: &str, parent: &str) -> Result<(), OneError> {
        self.deps
            .writer
            .provider()?
            .create_branch(&self.cx, &self.repo, name, parent)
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

        async fn create_branch(&self, name: &str, parent: &str) -> Result<(), OneError> {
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
                Ok(())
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

    /// Decision 29: an index names a place in a list, not an item. When another item stands there
    /// since the person read it, the change would reach that one: the person is asked, also when the
    /// two hold the same value at the path.
    #[tokio::test]
    async fn another_item_at_the_same_place_of_a_list_asks_the_person() {
        let needs = |names: &[&str]| {
            names.iter().fold(
                "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n  needs:\n".to_owned(),
                |text, name| {
                    text + &format!(
                        "    - name: {name}\n      type: files\n      optional: false\n"
                    )
                },
            )
        };
        let yes = json!(true);
        let path = "/spec/needs/1/optional";
        for (now, answer) in [
            // The first was taken out: `c` stands where `b` did.
            (needs(&["a", "c"]), None),
            (needs(&["a"]), None),
            (needs(&["new", "a", "b"]), None),
            // The same item, another value of it changed, or another item changed.
            (needs(&["a", "b", "c", "d"]), Some("b")),
            (needs(&["x", "b"]), Some("b")),
            (needs(&["a", "b"]).replacen("files", "sql", 2), Some("b")),
        ] {
            let host = Host::new(&needs(&["a", "b", "c"]), Guard::Open);
            host.with(|s| s.advance("main", "c0", &now).unwrap());
            let written = write(&host, &asked(path, Some(&yes), "c0")).await;
            match answer {
                None => {
                    let Err(OneError::Conflict(why)) = written else {
                        panic!("{now}: {written:?}");
                    };
                    assert!(why.starts_with("moved: "), "{why}");
                    assert!(why.contains(path), "{why}");
                    assert_eq!(host.main(), now);
                }
                Some(name) => {
                    assert!(
                        matches!(written, Ok(Written::Committed { .. })),
                        "{now}: {written:?}"
                    );
                    let data = read(&host.main()).value.unwrap();
                    assert_eq!(data["spec"]["needs"][1]["name"], name);
                    assert_eq!(data["spec"]["needs"][1]["optional"], true);
                }
            }
        }

        // Items without a name are the same when all else of them is.
        let list = |items: &[&str]| {
            items.iter().fold(
                "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n  x-rows:\n".to_owned(),
                |text, item| text + &format!("    - at: {item}\n      on: 1\n"),
            )
        };
        for (now, moved) in [(list(&["b"]), true), (list(&["a", "c"]), false)] {
            let host = Host::new(&list(&["a", "b"]), Guard::Open);
            host.with(|s| s.advance("main", "c0", &now).unwrap());
            let two = json!(2);
            let written = write(&host, &asked("/spec/x-rows/0/on", Some(&two), "c0")).await;
            assert_eq!(written.is_err(), moved, "{now}: {written:?}");
        }
        // The same name given by someone else meanwhile: nothing is left to choose.
        let host = Host::new(&needs(&["a", "b"]), Guard::Open);
        host.with(|s| s.advance("main", "c0", &needs(&["a", "x"])).unwrap());
        let name = json!("x");
        assert_eq!(
            write(&host, &asked("/spec/needs/1/name", Some(&name), "c0"))
                .await
                .unwrap(),
            Written::Unchanged { at: "c1".into() }
        );
    }

    /// Decision 28: what is written is read as a push reads it, so a change that adds an error is
    /// refused with that error; one the document had already holds no other change up.
    #[tokio::test]
    async fn a_change_that_adds_an_error_is_refused() {
        let host = Host::new(TEXT, Guard::Open);
        let wrong = json!({ "not": "a command" });
        let secret = json!([{ "name": "KEY", "secret": true, "value": "a1B2c3D4" }]);
        let key = ["sk", "live", &"a1B2c3D4".repeat(3)].join("_");
        let looks_secret = json!([{ "name": "REGION", "value": key }]);
        let no_type = json!([{ "name": "db" }]);
        for (path, value, code, at) in [
            (
                "/spec/build/command",
                &wrong,
                "invalid_type",
                "/spec/build/command",
            ),
            ("/spec/buidl", &wrong, "unknown_field", "/spec/buidl"),
            ("/spec/needs", &no_type, "required", "/spec/needs/0/type"),
            (
                "/spec/env",
                &secret,
                "secret_in_document",
                "/spec/env/0/value",
            ),
            (
                "/spec/env",
                &looks_secret,
                "secret_in_document",
                "/spec/env/0/value",
            ),
        ] {
            let written = write(&host, &asked(path, Some(value), "c0")).await;
            let Err(OneError::Invalid(why)) = &written else {
                panic!("{path}: {written:?}");
            };
            assert!(why.starts_with(&format!("{code}: ")), "{why}");
            assert!(why.contains(&format!("`{at}`")), "{why}");
            assert!(!why.contains("a1B2"), "never the value: {why}");
        }
        assert!(host.calls().is_empty(), "{:?}", host.calls());

        let broken = TEXT.replace("npm run build ", "{ a: 1 } ");
        let host = Host::new(&broken, Guard::Open);
        let value = json!("store");
        write(&host, &asked("/name", Some(&value), "c0"))
            .await
            .unwrap();
        write(
            &host,
            &asked("/spec/build/command", Some(&json!("make")), "c1"),
        )
        .await
        .unwrap();
        assert!(host.main().contains("command: make"));

        // An item taken out moves the error of the next one to another place: none is added. The
        // type of a need taken out is an error the document did not have.
        let needs = "kind: app\nname: shop\nspec:\n  appSpecVersion: 2\n  needs:\n    - name: a\n      type: files\n    - name: b\n";
        let host = Host::new(needs, Guard::Open);
        let refused = write(&host, &asked("/spec/needs/0/type", None, "c0")).await;
        assert!(
            matches!(&refused, Err(OneError::Invalid(why)) if why.starts_with("required: ")),
            "{refused:?}"
        );
        write(&host, &asked("/spec/needs/0", None, "c0"))
            .await
            .unwrap();
        assert!(!host.main().contains("name: a"), "{}", host.main());
    }

    /// Where it is no error, a value that looks like a secret is written, and the answer says so, with
    /// its place and never with the value.
    #[test]
    fn a_value_that_looks_like_a_secret_is_told() {
        let key = ["sk", "live", &"a1B2c3D4".repeat(3)].join("_");
        let value = json!([{ "name": "a/b", "x-a/b": [key.clone()], "note": "a plain text" }]);
        let told = looks_secret("/spec/x-rows", Some(&value));
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0]["code"], "looks_like_a_secret");
        assert_eq!(told[0]["path"], "/spec/x-rows/0/x-a~1b/0");
        assert!(!json!(told).to_string().contains("a1B2"), "{told:?}");
        assert_eq!(looks_secret("/spec/x", Some(&json!(key))).len(), 1);
        assert!(looks_secret("/spec/x", Some(&json!("npm run build"))).is_empty());
        assert!(looks_secret("/spec/x", None).is_empty());
    }

    #[test]
    fn only_a_full_id_names_a_commit() {
        assert!(is_commit(&"0a".repeat(20)) && is_commit(&"0A".repeat(32)));
        for at in ["main", "refs/heads/main", "HEAD", "0a0a0a0a", "", "3"] {
            assert!(!is_commit(at), "{at}");
        }
        assert!(!is_commit(&"0g".repeat(20)) && !is_commit(&"0a".repeat(21)));
    }

    /// A path stands in the commit's message as one line, whatever it holds, and its title is one a
    /// host takes.
    #[test]
    fn a_message_is_one_line_and_a_body() {
        let plain = message("/spec/build/command", Some(&json!(1)), Some("acc_1"));
        assert!(
            plain.starts_with("Set `/spec/build/command` in the App document\n\nChanged"),
            "{plain}"
        );
        let odd = message("/spec/x-a`b\nCo-Authored-By: someone", None, None);
        let title = odd.lines().next().unwrap();
        assert_eq!(
            title,
            "Remove `/spec/x-a\\u0060b\\nCo-Authored-By: someone` in the App document"
        );
        let long = format!("/spec/x-{}", "é".repeat(3000));
        let told = message(&long, Some(&json!(1)), Some("acc_1"));
        let (title, body) = told.split_once("\n\n").unwrap();
        assert!(title.chars().count() < 200, "{title}");
        assert!(title.contains("…` in the App document"), "{title}");
        assert!(body.contains(&"é".repeat(1000)) && body.chars().count() < 3000);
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

    /// A branch an earlier change left (its pull request closed, or never opened) keeps nobody from
    /// making the change: it goes to the next free name. When all are taken the person is told so,
    /// also where the change goes to a pull request because the branch is protected.
    #[tokio::test]
    async fn a_branch_name_that_is_taken_gives_way_to_the_next_one() {
        let value = json!("pnpm build");
        let host = Host::new(TEXT, Guard::Conflict);
        let ask = asked("/spec/build/command", Some(&value), "c0");
        let mut branches = Vec::new();
        for _ in 0..10 {
            let Written::Proposed { branch, commit, .. } = write(&host, &ask).await.unwrap() else {
                panic!("no pull request");
            };
            assert_eq!(host.with(|s| s.branches[&branch].clone()), commit);
            branches.push(branch);
        }
        let first = branches[0].clone();
        assert_eq!(branches[1], format!("{first}-2"));
        assert_eq!(branches[9], format!("{first}-10"));

        let refused = write(&host, &ask).await.unwrap_err();
        let OneError::Conflict(why) = refused else {
            panic!("{refused:?}");
        };
        assert!(why.contains(&first) && why.contains("delete"), "{why}");
        assert_eq!(host.with(|s| s.pulls.len()), 10);
        only_forward(&host);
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
            async fn create_branch(&self, name: &str, parent: &str) -> Result<(), OneError> {
                self.0.create_branch(name, parent).await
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
