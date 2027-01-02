//! The files of a build result, part by part: named with `/` on every system, links never
//! followed, sizes known before a byte is read.

use std::path::{Path, PathBuf};

use crate::layout::{Layout, joined};
use crate::{FILE_MISSING, PackError, PackIssue, Part};

/// A file found below the folder of a part.
pub(crate) struct Found {
    /// Its name in the package.
    pub(crate) name: String,
    /// Where it stands in the build result, written with `/`.
    pub(crate) at: String,
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
}

/// What the build result holds for each part, and what cannot be packed.
pub(crate) struct Gathered {
    pub(crate) worker: Vec<Found>,
    pub(crate) assets: Vec<Found>,
    pub(crate) migrations: Vec<Found>,
    pub(crate) issues: Vec<PackIssue>,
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
/// parts that lie below its own, so no file is packed twice.
pub(crate) fn gather(result: &Path, layout: &Layout) -> Result<Gathered, PackError> {
    let mut issues = Vec::new();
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
        worker = files(result, folder, &others(folder), &mut issues)?;
    }
    let mut assets = Vec::new();
    if let Some(folder) = layout.assets.as_deref() {
        assets = files(result, folder, &others(folder), &mut issues)?;
    }
    let mut migrations = Vec::new();
    for need in &layout.migrations {
        for mut file in files(result, &need.dir, &others(&need.dir), &mut issues)? {
            file.name = joined(&need.need, &file.name);
            migrations.push(file);
        }
    }
    Ok(Gathered {
        worker,
        assets,
        migrations,
        issues,
    })
}

/// The files below `folder` of `result`, named relative to it, leaving out the folders in `skip`.
/// A link, a device or a name that is not UTF-8 is an issue and is never followed.
fn files(
    result: &Path,
    folder: &str,
    skip: &[&str],
    issues: &mut Vec<PackIssue>,
) -> Result<Vec<Found>, PackError> {
    // Each step to the folder is a folder of its own, not a link to one.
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
                return Ok(Vec::new());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                issues.push(PackIssue::new(
                    FILE_MISSING,
                    folder,
                    "The build made no folder where the document points.",
                ));
                return Ok(Vec::new());
            }
            Err(error) => return Err(read_failed(&start)(error)),
        }
    }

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
            if meta.is_dir() {
                if !skip.contains(&at.as_str()) {
                    folders.push((path, inner));
                }
            } else if meta.is_file() {
                found.push(Found {
                    name: inner,
                    at,
                    path,
                    size: meta.len(),
                });
            } else {
                issues.push(PackIssue::unsafe_because(
                    "not_a_file",
                    at,
                    "Only ordinary files are packed; links are never followed.",
                ));
            }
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
