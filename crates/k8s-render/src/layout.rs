//! The `flat` layout of a `GitOps` target (spec 028 / H07 decision 27): a resource's objects as
//! files of the repository, `<path>/<namespace>/<kind>-<name>.yaml`, and the namespace's
//! `kustomization.yaml`, which lists them and carries the render's marker.
//!
//! Each object file holds the object as the render writes it ([`crate::fleet_v1::json::pretty`]:
//! JSON, which is YAML), so a file's content depends on the object only. Ever One writes only
//! files its own marked `kustomization.yaml` lists, and lists only files it wrote: a file someone
//! else put in the folder survives every release (A-H07-4), and a folder whose `kustomization.yaml`
//! lacks the marker is refused rather than taken over.
//!
//! One namespace holds several resources: a resource's files are told apart by their names
//! (every object a resource is made of is named `<resource>-…`, decision 24), so a release of one
//! resource rewrites its own entries and keeps every other one.

use std::collections::{BTreeMap, BTreeSet};

use crate::fleet_v1::json::pretty;
use crate::objects::ObjectSet;

/// The first line of a `kustomization.yaml` Ever One writes.
pub const MARKER: &str = "# Rendered by Ever One (spec 028, layout flat). Ever One rewrites the files listed below at each release; files it does not list are left alone.";

/// The kustomization's file name.
pub const KUSTOMIZATION: &str = "kustomization.yaml";

/// The folder of `namespace` under `path` (`""` = the repository's root).
#[must_use]
pub fn folder(path: &str, namespace: &str) -> String {
    let path = path.trim_matches('/');
    if path.is_empty() {
        namespace.to_owned()
    } else {
        format!("{path}/{namespace}")
    }
}

/// An object's file name in its namespace's folder: `<kind>-<name>.yaml`, kind in lower case.
#[must_use]
pub fn file_name(kind: &str, name: &str) -> String {
    format!("{}-{name}.yaml", kind.to_ascii_lowercase())
}

/// The files of `objects` (names in the folder → contents), one per object.
#[must_use]
pub fn files(objects: &ObjectSet) -> BTreeMap<String, String> {
    objects
        .objects()
        .iter()
        .map(|o| (file_name(o.info.kind, &o.name), pretty(&o.body)))
        .collect()
}

/// The `kustomization.yaml` listing `resources` (file names in the folder), sorted.
#[must_use]
pub fn kustomization(resources: &BTreeSet<String>) -> String {
    let mut out =
        format!("{MARKER}\napiVersion: kustomize.config.k8s.io/v1beta1\nkind: Kustomization\n");
    if resources.is_empty() {
        out.push_str("resources: []\n");
    } else {
        out.push_str("resources:\n");
        for r in resources {
            out.push_str("  - ");
            out.push_str(r);
            out.push('\n');
        }
    }
    out
}

/// The files a marked `kustomization.yaml` lists; `None` when the text lacks the marker (a
/// folder Ever One did not write).
#[must_use]
pub fn listed(text: &str) -> Option<BTreeSet<String>> {
    if text.lines().next() != Some(MARKER) {
        return None;
    }
    let mut out = BTreeSet::new();
    let mut inside = false;
    for line in text.lines() {
        if line.starts_with("resources:") {
            inside = true;
            continue;
        }
        if inside {
            match line.strip_prefix("  - ") {
                Some(entry) => {
                    out.insert(entry.trim().to_owned());
                }
                None => inside = false,
            }
        }
    }
    Some(out)
}

/// One resource's change to a folder.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Change {
    /// Files to write (names in the folder → contents), the kustomization included when it
    /// changes.
    pub write: BTreeMap<String, String>,
    /// Files to delete (names in the folder).
    pub delete: BTreeSet<String>,
}

impl Change {
    /// Nothing to commit.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.write.is_empty() && self.delete.is_empty()
    }
}

/// What a release of the resource whose objects are named `<owner>-…` changes in a folder that
/// holds `current` (names → contents, as read from the branch; `None` for a missing file is not
/// passed: absent names are simply absent), to hold `ours` (its rendered files). Files of other
/// resources and files the kustomization does not list are never written or deleted.
///
/// # Errors
/// The folder has a `kustomization.yaml` without the marker: Ever One did not write it.
pub fn change(
    current: &BTreeMap<String, String>,
    owner: &str,
    ours: &BTreeMap<String, String>,
) -> Result<Change, String> {
    let listed = match current.get(KUSTOMIZATION) {
        Some(text) => listed(text).ok_or_else(|| {
            format!("the folder's {KUSTOMIZATION} was not written by Ever One; it is left alone")
        })?,
        None => BTreeSet::new(),
    };
    let mine = |name: &str| {
        name.split_once('-').is_some_and(|(_, rest)| {
            rest.starts_with(&format!("{owner}-")) || rest == format!("{owner}.yaml")
        })
    };
    let mut change = Change::default();
    for (name, content) in ours {
        if current.get(name) != Some(content) {
            change.write.insert(name.clone(), content.clone());
        }
    }
    for name in listed.iter().filter(|n| mine(n) && !ours.contains_key(*n)) {
        change.delete.insert(name.clone());
    }
    let mut resources: BTreeSet<String> = listed.iter().filter(|n| !mine(n)).cloned().collect();
    resources.extend(ours.keys().cloned());
    let wanted = kustomization(&resources);
    if current.get(KUSTOMIZATION) != Some(&wanted) {
        change.write.insert(KUSTOMIZATION.to_owned(), wanted);
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{KUSTOMIZATION, MARKER, change, file_name, folder, kustomization, listed};

    fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn paths_and_names() {
        assert_eq!(folder("", "shop-prod"), "shop-prod");
        assert_eq!(folder("/apps/", "shop-prod"), "apps/shop-prod");
        assert_eq!(
            file_name("Deployment", "res-web"),
            "deployment-res-web.yaml"
        );
    }

    #[test]
    fn a_kustomization_reads_back_and_a_foreign_one_is_refused() {
        let list = ["a.yaml".to_owned(), "b.yaml".to_owned()]
            .into_iter()
            .collect();
        let text = kustomization(&list);
        assert!(text.starts_with(MARKER));
        assert_eq!(listed(&text), Some(list));
        assert_eq!(listed("resources:\n  - a.yaml\n"), None);
    }

    /// A-H07-4's file half: a release writes its own files once, deletes only its own dropped
    /// files, keeps another resource's entries and a foreign file; the same release again
    /// changes nothing; a folder Ever One did not write is refused.
    #[test]
    fn a_release_changes_only_its_own_files() {
        let ours = files(&[
            ("deployment-res-a-web.yaml", "A1"),
            ("service-res-a-web.yaml", "S1"),
        ]);
        let first = change(&files(&[("notes.md", "hand-written")]), "res-a", &ours).unwrap();
        assert_eq!(first.write.len(), 3, "two objects and the kustomization");
        assert!(first.delete.is_empty());
        // The folder after the first release, with another resource's file in it.
        let mut now = files(&[
            ("notes.md", "hand-written"),
            ("deployment-res-b-api.yaml", "B1"),
        ]);
        now.extend(first.write.clone());
        let mut list: std::collections::BTreeSet<String> = listed(&now[KUSTOMIZATION]).unwrap();
        list.insert("deployment-res-b-api.yaml".into());
        now.insert(KUSTOMIZATION.into(), kustomization(&list));
        assert!(
            change(&now, "res-a", &ours).unwrap().is_empty(),
            "no change, no commit"
        );
        // The service goes, the deployment changes.
        let next = files(&[("deployment-res-a-web.yaml", "A2")]);
        let second = change(&now, "res-a", &next).unwrap();
        assert_eq!(
            second.delete.iter().collect::<Vec<_>>(),
            ["service-res-a-web.yaml"]
        );
        assert_eq!(second.write["deployment-res-a-web.yaml"], "A2");
        let kept = listed(&second.write[KUSTOMIZATION]).unwrap();
        assert!(
            kept.contains("deployment-res-b-api.yaml"),
            "another resource's entry stays"
        );
        assert!(
            !kept.contains("notes.md") && !second.delete.contains("notes.md"),
            "a foreign file is never listed or deleted"
        );
        let foreign = files(&[(KUSTOMIZATION, "resources:\n  - x.yaml\n")]);
        assert!(change(&foreign, "res-a", &ours).is_err());
    }
}
