//! Which folders of a build result make which part of a package, as the App document says.

use ever_app_package::PackageForm;
use serde_json::Value;

use crate::PackIssue;

/// Which folders of the build result make which part of one package. Every path is relative to
/// the build result and written with `/`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Layout {
    /// The app's name.
    pub name: String,
    /// The form packed.
    pub form: PackageForm,
    /// The worker code: only for the form `worker`.
    pub worker: Option<Worker>,
    /// The folder of the static files (`worker.assets.dir` or `static.dir`).
    pub assets: Option<String>,
    /// The migrations, one entry per need of type `sql` with a folder.
    pub migrations: Vec<Migrations>,
}

/// The worker code: the files below `folder`, named relative to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Worker {
    /// The folder of `worker.entry` (empty for the root of the result).
    pub folder: String,
    /// The entry's name in the archive: the file name of `worker.entry`.
    pub entry: String,
}

impl Worker {
    /// `worker.entry` as the document writes it.
    #[must_use]
    pub fn entry_path(&self) -> String {
        joined(&self.folder, &self.entry)
    }
}

/// The migrations of one need: the files below `dir`, named `<need>/<path below dir>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Migrations {
    /// The need's name, the first segment of each migration's name.
    pub need: String,
    /// `migrations.dir`.
    pub dir: String,
    /// The files `migrations.contract` names: by their path in the result or below `dir`.
    pub contract: Vec<String>,
}

/// `folder/name`, or `name` alone in the root.
pub(crate) fn joined(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// A path of the document in one form: no `./`, no empty segment, no `/` at either end. `None`
/// for a path that leaves the result, which the reader refused already.
fn normal(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn form_named(name: &str) -> Option<PackageForm> {
    match name {
        "worker" => Some(PackageForm::Worker),
        "static" => Some(PackageForm::Static),
        "container" => Some(PackageForm::Container),
        _ => None,
    }
}

/// A folder the document names at `pointer` of `block`, or why not.
fn folder(block: &Value, pointer: &str, at: &str, issues: &mut Vec<PackIssue>) -> Option<String> {
    let Some(path) = text(block, pointer) else {
        issues.push(PackIssue::new(
            "required",
            at,
            "The form packed needs this folder.",
        ));
        return None;
    };
    let cleaned = normal(path);
    if cleaned.is_none() {
        issues.push(PackIssue::new(
            "path_outside",
            at,
            "The path leaves the build result.",
        ));
    }
    cleaned
}

/// The block of `runtime` that describes the form `wanted` and where it stands: `runtime` itself
/// for the document's own form, otherwise the entry of `alternatives` with that form.
fn block_of<'a>(
    runtime: &'a Value,
    own: PackageForm,
    wanted: PackageForm,
    issues: &mut Vec<PackIssue>,
) -> Option<(&'a Value, String)> {
    if wanted == own {
        return Some((runtime, "/spec/runtime".to_owned()));
    }
    let alternatives = runtime.get("alternatives").and_then(Value::as_array);
    let found = alternatives
        .into_iter()
        .flatten()
        .enumerate()
        .find(|(_, alternative)| text(alternative, "/form").and_then(form_named) == Some(wanted));
    if found.is_none() {
        issues.push(PackIssue::new(
            "required",
            "/spec/runtime/alternatives",
            format!("The document has no form `{}` to pack.", wanted.name()),
        ));
    }
    found.map(|(index, alternative)| (alternative, format!("/spec/runtime/alternatives/{index}")))
}

/// A folder of the document at `at` that another part has already.
fn shared_folder(at: &str) -> PackIssue {
    PackIssue::unsafe_because(
        "path_twice",
        at,
        "Another part of the package has this folder, so its files would be packed twice: give \
         each part a folder of its own.",
    )
}

/// The migrations of the document's needs, each in a folder that is none of `others`.
fn migrations_of(
    value: &Value,
    others: [Option<&str>; 2],
    issues: &mut Vec<PackIssue>,
) -> Vec<Migrations> {
    let needs = value.pointer("/spec/needs").and_then(Value::as_array);
    let mut migrations = Vec::new();
    for (index, need) in needs.into_iter().flatten().enumerate() {
        if text(need, "/type") != Some("sql") || need.pointer("/migrations/dir").is_none() {
            continue;
        }
        let at = format!("/spec/needs/{index}/migrations/dir");
        let Some(dir) = folder(need, "/migrations/dir", &at, issues) else {
            continue;
        };
        if others.contains(&Some(dir.as_str())) {
            issues.push(shared_folder(&at));
        }
        let contract = need
            .pointer("/migrations/contract")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(normal)
            .collect();
        migrations.push(Migrations {
            need: text(need, "/name").unwrap_or_default().to_owned(),
            dir,
            contract,
        });
    }
    migrations
}

/// The layout of the form `form` (the document's own when `None`) of a document read with no
/// error: `value` is its value, `version` the version it states.
///
/// # Errors
/// The document has no such form, misses a folder that form needs, or gives two parts the same
/// folder.
pub fn layout_of(
    value: &Value,
    version: Option<u32>,
    form: Option<PackageForm>,
) -> Result<Layout, Vec<PackIssue>> {
    let mut issues = Vec::new();
    let name = text(value, "/name").unwrap_or_default().to_owned();
    let runtime = value.pointer("/spec/runtime").unwrap_or(&Value::Null);
    // Version 1 documents are `container`; a form left out is `container` too (S1 §3.1).
    let own = if version == Some(1) {
        PackageForm::Container
    } else {
        text(runtime, "/form")
            .and_then(form_named)
            .unwrap_or(PackageForm::Container)
    };
    let wanted = form.unwrap_or(own);
    let (mut worker, mut assets) = (None, None);
    let mut assets_at = String::new();
    if let Some((block, at)) = block_of(runtime, own, wanted, &mut issues) {
        match wanted {
            PackageForm::Worker => {
                let entry = folder(
                    block,
                    "/worker/entry",
                    &format!("{at}/worker/entry"),
                    &mut issues,
                );
                worker = entry.map(|entry| match entry.rsplit_once('/') {
                    Some((folder, file)) => Worker {
                        folder: folder.to_owned(),
                        entry: file.to_owned(),
                    },
                    None => Worker {
                        folder: String::new(),
                        entry,
                    },
                });
                if block.pointer("/worker/assets").is_some() {
                    assets_at = format!("{at}/worker/assets/dir");
                    assets = folder(block, "/worker/assets/dir", &assets_at, &mut issues);
                }
            }
            PackageForm::Static => {
                assets = folder(
                    block,
                    "/static/dir",
                    &format!("{at}/static/dir"),
                    &mut issues,
                );
            }
            PackageForm::Container => {}
        }
    }

    // The worker's code and its static files in one folder would be packed as both, for anyone to
    // read.
    let code = worker.as_ref().map(|worker| worker.folder.as_str());
    if assets.is_some() && assets.as_deref() == code {
        issues.push(shared_folder(&assets_at));
    }
    let migrations = migrations_of(value, [code, assets.as_deref()], &mut issues);

    if issues.is_empty() {
        Ok(Layout {
            name,
            form: wanted,
            worker,
            assets,
            migrations,
        })
    } else {
        Err(issues)
    }
}
