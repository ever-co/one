//! The files of a build result, part by part: named with `/` on every system, links never
//! followed, sizes known before a byte is read.

use std::path::{Path, PathBuf};

use crate::layout::{Layout, joined};
use crate::scan;
use crate::{FILE_MISSING, LINK_OUTSIDE, LeftOut, PackError, PackIssue, Part, SECRET_FOUND};

/// A file found below the folder of a part.
pub(crate) struct Found {
    /// Its name in the package.
    pub(crate) name: String,
    /// Where it stands in the build result, written with `/`.
    pub(crate) at: String,
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
}

/// What the build result holds for each part, what cannot be packed, and what was left out.
pub(crate) struct Gathered {
    pub(crate) worker: Vec<Found>,
    pub(crate) assets: Vec<Found>,
    pub(crate) migrations: Vec<Found>,
    pub(crate) issues: Vec<PackIssue>,
    pub(crate) left_out: Vec<LeftOut>,
}

fn read_failed(path: &Path) -> impl FnOnce(std::io::Error) -> PackError + '_ {
    move |error| PackError::Read {
        path: path.to_owned(),
        error,
    }
}

/// `true` when `inner` is `outer` or lies below it.
fn below(inner: &str, outer: &str) -> bool {
    outer.is_empty()
        || inner == outer
        || inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The files of every part of `layout` in `result`. Each part leaves out the folders of the other
/// parts that lie below its own, and no two parts have the same folder ([`crate::layout_of`]), so
/// no file is packed twice.
pub(crate) fn gather(result: &Path, layout: &Layout) -> Result<Gathered, PackError> {
    let mut issues = Vec::new();
    let mut left_out = Vec::new();
    let worker_folder = layout.worker.as_ref().map(|worker| worker.folder.as_str());
    let migration_dirs: Vec<&str> = layout.migrations.iter().map(|m| m.dir.as_str()).collect();
    let all: Vec<&str> = worker_folder
        .into_iter()
        .chain(layout.assets.as_deref())
        .chain(migration_dirs.iter().copied())
        .collect();
    let others = |own: &str| -> Vec<&str> {
        all.iter()
            .copied()
            .filter(|other| *other != own && below(other, own))
            .collect()
    };

    let mut worker = Vec::new();
    if let Some(folder) = worker_folder {
        worker = files(result, folder, &others(folder), &mut issues, &mut left_out)?;
    }
    let mut assets = Vec::new();
    if let Some(folder) = layout.assets.as_deref() {
        assets = files(result, folder, &others(folder), &mut issues, &mut left_out)?;
    }
    let mut migrations = Vec::new();
    for need in &layout.migrations {
        let skip = others(&need.dir);
        for mut file in files(result, &need.dir, &skip, &mut issues, &mut left_out)? {
            file.name = joined(&need.need, &file.name);
            migrations.push(file);
        }
    }
    Ok(Gathered {
        worker,
        assets,
        migrations,
        issues,
        left_out,
    })
}

/// Where a link inside the folder of a part leads.
enum Linked {
    /// A file below the folder (its links resolved): packed as a copy, under the link's name.
    File(u64),
    /// A folder below it: never followed.
    Folder,
    /// Out of the folder, into what its part leaves out, or nowhere.
    Outside,
    /// A file kept out by its name: the reason and a sentence.
    KeptOut(&'static str, &'static str),
}

/// Where the link `path` leads, in the part whose folder is `folder` (`root` once resolved) and
/// which leaves out the folders in `skip`.
fn linked(root: &Path, path: &Path, folder: &str, skip: &[&str]) -> Linked {
    let Ok(target) = std::fs::canonicalize(path) else {
        return Linked::Outside;
    };
    let Ok(inside) = target.strip_prefix(root) else {
        return Linked::Outside;
    };
    if left_out(inside, folder, skip) {
        return Linked::Outside;
    }
    match std::fs::metadata(&target) {
        Ok(meta) if meta.is_file() => {
            let name = target.file_name().unwrap_or_default().to_string_lossy();
            scan::kept_out(&name).map_or(Linked::File(meta.len()), |(reason, message)| {
                Linked::KeptOut(reason, message)
            })
        }
        Ok(_) => Linked::Folder,
        Err(_) => Linked::Outside,
    }
}

/// Whether the part whose folder is `folder` leaves out what stands at `inside` in it: version
/// control's, or in a folder of `skip`, another part's. A link gives it another name, not another
/// judgement.
fn left_out(inside: &Path, folder: &str, skip: &[&str]) -> bool {
    let mut at = folder.to_owned();
    inside.components().any(|step| {
        let name = step.as_os_str().to_string_lossy();
        at = joined(&at, &name);
        scan::version_control(&name) || skip.contains(&at.as_str())
    })
}

/// A file that its own name, or that of the file it links to, keeps out of every package.
fn kept_out(at: String, reason: &'static str, message: &str) -> PackIssue {
    PackIssue {
        reason: Some(reason),
        ..PackIssue::new(SECRET_FOUND, at, message)
    }
}

/// The folder `folder` of `result`, each step to it a folder of its own, not a link to one. `None`,
/// with the issue said, when a step is a link or a file, or the build made no such folder.
fn folder_at(
    result: &Path,
    folder: &str,
    issues: &mut Vec<PackIssue>,
) -> Result<Option<PathBuf>, PackError> {
    let mut start = result.to_owned();
    let mut walked = String::new();
    for part in folder.split('/').filter(|part| !part.is_empty()) {
        start.push(part);
        walked = joined(&walked, part);
        match std::fs::symlink_metadata(&start) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                issues.push(PackIssue::unsafe_because(
                    "not_a_file",
                    &walked,
                    "A folder of the document is a link or a file here; links are never followed.",
                ));
                return Ok(None);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                issues.push(PackIssue::new(
                    FILE_MISSING,
                    folder,
                    "The build made no folder where the document points.",
                ));
                return Ok(None);
            }
            Err(error) => return Err(read_failed(&start)(error)),
        }
    }
    Ok(Some(start))
}

/// The files below `folder` of `result`, named relative to it, leaving out the folders in `skip`.
/// What version control keeps is left out, and said so in `left_out`. What is never in a package
/// is an issue: a file kept out by its name, a link out of the folder, a link to a folder, a
/// device, a name that is not UTF-8. Where a link leads is its fully resolved path (every further
/// link and `..`), held against the part's folder resolved the same way, and judged as the file
/// there is under its own name.
fn files(
    result: &Path,
    folder: &str,
    skip: &[&str],
    issues: &mut Vec<PackIssue>,
    left_out: &mut Vec<LeftOut>,
) -> Result<Vec<Found>, PackError> {
    let Some(start) = folder_at(result, folder, issues)? else {
        return Ok(Vec::new());
    };
    // Links are judged against the folder as the system resolves it.
    let root = std::fs::canonicalize(&start).map_err(read_failed(&start))?;
    let mut found = Vec::new();
    let mut folders = vec![(start, String::new())];
    while let Some((dir, name)) = folders.pop() {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(read_failed(&dir))? {
            entries.push(entry.map_err(read_failed(&dir))?);
        }
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let Ok(file_name) = entry.file_name().into_string() else {
                issues.push(PackIssue::unsafe_because(
                    "path_form",
                    joined(folder, &joined(&name, &entry.file_name().to_string_lossy())),
                    "The name is not UTF-8, so systems would read it differently.",
                ));
                continue;
            };
            let inner = joined(&name, &file_name);
            let at = joined(folder, &inner);
            let meta = std::fs::symlink_metadata(&path).map_err(read_failed(&path))?;
            // What version control keeps is left out, not refused: a part whose folder is a
            // checkout (a static site served from its root) still packs. `.git` is a folder in a
            // checkout and a file in a worktree or a submodule.
            if scan::version_control(&file_name) {
                left_out.push(LeftOut {
                    path: at,
                    kind: "version_control",
                });
                continue;
            }
            if meta.is_dir() {
                if !skip.contains(&at.as_str()) {
                    folders.push((path, inner));
                }
                continue;
            }
            if let Some((reason, message)) = scan::kept_out(&file_name) {
                issues.push(kept_out(at, reason, message));
                continue;
            }
            let size = if meta.is_file() {
                meta.len()
            } else if meta.is_symlink() {
                match linked(&root, &path, folder, skip) {
                    Linked::File(size) => size,
                    Linked::KeptOut(reason, message) => {
                        issues.push(kept_out(at, reason, message));
                        continue;
                    }
                    Linked::Folder => {
                        issues.push(PackIssue::unsafe_because(
                            "not_a_file",
                            at,
                            "A link to a folder is not followed: let the build write the files.",
                        ));
                        continue;
                    }
                    Linked::Outside => {
                        issues.push(PackIssue::new(
                            LINK_OUTSIDE,
                            at,
                            "The link leads out of the folder of its part, into what the part \
                             leaves out, or nowhere.",
                        ));
                        continue;
                    }
                }
            } else {
                issues.push(PackIssue::unsafe_because(
                    "not_a_file",
                    at,
                    "Only ordinary files are packed.",
                ));
                continue;
            };
            found.push(Found {
                name: inner,
                at,
                path,
                size,
            });
        }
    }
    found.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Ok(found)
}

/// The bytes of `files` together, as their sizes say.
pub(crate) fn size_of(files: &[Found]) -> u64 {
    files.iter().map(|file| file.size).sum()
}

/// The bytes of each file.
pub(crate) fn read(found: Vec<Found>) -> Result<Part, PackError> {
    let mut files = Vec::with_capacity(found.len());
    for file in found {
        let bytes = std::fs::read(&file.path).map_err(read_failed(&file.path))?;
        files.push((file.name, file.at, bytes));
    }
    Ok(Part { files })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::left_out;

    /// What a link leads to is judged by where it stands, on every system.
    #[test]
    fn what_a_part_leaves_out_stays_out_behind_a_link() {
        let skip = ["dist/client", "dist/a/b"];
        for inside in [
            ".git/config",
            "vendor/.GIT/config",
            "vendor/.git",
            "client/index.html",
            "a/b/c/d.js",
            "client",
        ] {
            assert!(left_out(Path::new(inside), "dist", &skip), "{inside}");
        }
        for inside in ["index.js", "a/c.js", "clients/a.js", ".github/a.js", ""] {
            assert!(!left_out(Path::new(inside), "dist", &skip), "{inside}");
        }
        assert!(left_out(Path::new("client/a.css"), "", &["client"]));
    }
}
