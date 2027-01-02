//! Overlays (spec 029 / H08 decision 18, A-H08-14): files created, replaced or deleted in a
//! checkout after it is fetched and before it is built, so a resource can change one file
//! without forking the repository.
//!
//! An overlay names a path relative to the source's `root_dir` and either inline `content` (at
//! most 64 KiB) or an H09 file variable (`file: var_…`), which the build resolves. Three things
//! live here so every party applies the same rules:
//!
//! - [`problems`]: what is wrong with a list on its own (the spec check refuses it at write
//!   time).
//! - [`apply`]: applies resolved overlays to a checkout, refusing absolute paths, `..`, and any
//!   path through or onto a symlink, even one the repository itself holds (spec H11's builder
//!   calls it).
//! - [`fingerprint`]: the overlays' content hash, which joins the build fingerprint and the
//!   release's source, so a rollback restores them.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The most overlays a source holds.
pub const OVERLAYS_MAX: usize = 64;
/// The most inline content an overlay holds.
pub const CONTENT_MAX: usize = 64 * 1024;

/// What an overlay does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayOp {
    /// Adds a file that must not exist yet.
    Create,
    /// Replaces a file that must exist.
    Replace,
    /// Removes a file that must exist.
    Delete,
}

impl OverlayOp {
    /// `create`, `replace`, `delete`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Replace => "replace",
            Self::Delete => "delete",
        }
    }
}

/// An overlay as a resource's source names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    /// Relative to the source's `root_dir`.
    pub path: String,
    /// What to do.
    pub op: OverlayOp,
    /// An H09 file variable (`var_…`) holding the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The content, inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// An overlay with its content read (a file variable resolved by the caller).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOverlay {
    /// Relative to the source's `root_dir`.
    pub path: String,
    /// What to do.
    pub op: OverlayOp,
    /// The content (`None` for a delete).
    pub content: Option<Vec<u8>>,
}

impl ResolvedOverlay {
    /// An overlay whose content is inline (`None` when it names a file variable, which the
    /// caller resolves).
    #[must_use]
    pub fn inline(overlay: &Overlay) -> Option<Self> {
        if overlay.file.is_some() {
            return None;
        }
        Some(Self {
            path: overlay.path.clone(),
            op: overlay.op,
            content: overlay.content.as_ref().map(|c| c.as_bytes().to_vec()),
        })
    }
}

/// A path's segments when it is one an overlay may name, or why not.
fn segments(path: &str) -> Result<Vec<&str>, &'static str> {
    if path.is_empty() {
        return Err("is empty");
    }
    if path.contains('\0') || path.contains('\\') {
        return Err("holds a backslash or NUL");
    }
    let bytes = path.as_bytes();
    if path.starts_with('/') || (bytes.len() >= 2 && bytes[1] == b':') {
        return Err("is absolute: overlays name paths relative to the root directory");
    }
    let mut out = Vec::new();
    for s in path.split('/') {
        match s {
            "" | "." => return Err("has an empty or `.` segment"),
            ".." => return Err("leaves the root directory (`..`)"),
            ".git" => return Err("is inside `.git`"),
            s => out.push(s),
        }
    }
    Ok(out)
}

/// Why `path` is not a relative path a source may name (inside its root, not through `.git`),
/// or `None` when it is fine. Inline build contexts use the same rule.
#[must_use]
pub fn path_problem(path: &str) -> Option<&'static str> {
    segments(path).err()
}

/// Whether `var` is a file variable's id (`var_<ULID>`).
fn is_variable_id(var: &str) -> bool {
    var.strip_prefix("var_").is_some_and(|ulid| {
        ulid.len() == 26
            && ulid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"ILOU".contains(&b)))
    })
}

/// What is wrong with a list of overlays on its own: `(index, field, why)`, `field` empty for the
/// overlay as a whole.
#[must_use]
pub fn problems(overlays: &[Overlay]) -> Vec<(usize, &'static str, String)> {
    let mut out = Vec::new();
    if overlays.len() > OVERLAYS_MAX {
        out.push((OVERLAYS_MAX, "", format!("at most {OVERLAYS_MAX} overlays")));
    }
    let mut seen: Vec<&str> = Vec::new();
    for (i, o) in overlays.iter().enumerate() {
        if let Err(why) = segments(&o.path) {
            out.push((i, "path", why.to_owned()));
        } else if seen.contains(&o.path.as_str()) {
            out.push((i, "path", "is named by another overlay".to_owned()));
        } else {
            seen.push(&o.path);
        }
        match (o.op, &o.file, &o.content) {
            (OverlayOp::Delete, None, None) => {}
            (OverlayOp::Delete, _, _) => {
                out.push((i, "", "a delete names no file or content".to_owned()));
            }
            (_, Some(_), None) | (_, None, Some(_)) => {}
            _ => out.push((i, "", "needs exactly one of `file`, `content`".to_owned())),
        }
        if let Some(var) = &o.file
            && !is_variable_id(var)
        {
            out.push((i, "file", "is not a file variable (var_…)".to_owned()));
        }
        if o.content.as_ref().is_some_and(|c| c.len() > CONTENT_MAX) {
            out.push((i, "content", format!("is over {CONTENT_MAX} bytes")));
        }
    }
    out
}

/// The overlays' fingerprint: SHA-256 over each overlay's operation, path and content hash, in
/// order; `None` for none, so a source without overlays keeps its build fingerprint.
#[must_use]
pub fn fingerprint(overlays: &[ResolvedOverlay]) -> Option<String> {
    if overlays.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    for o in overlays {
        hash.update(o.op.as_str().as_bytes());
        hash.update([0]);
        hash.update(o.path.as_bytes());
        hash.update([0]);
        match &o.content {
            Some(c) => hash.update(Sha256::digest(c)),
            None => hash.update([0u8; 32]),
        }
    }
    Some(hex::encode(hash.finalize()))
}

/// Why applying stopped.
#[derive(Debug)]
pub enum ApplyError {
    /// An overlay the checkout cannot take, named.
    Refused {
        /// The overlay's path.
        path: String,
        /// Why.
        why: String,
    },
    /// The local disk failed.
    Io(io::Error),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { path, why } => write!(f, "overlay `{path}` {why}"),
            Self::Io(e) => write!(f, "overlay: {e}"),
        }
    }
}

impl std::error::Error for ApplyError {}

fn refused(path: &str, why: impl Into<String>) -> ApplyError {
    ApplyError::Refused {
        path: path.to_owned(),
        why: why.into(),
    }
}

/// What is at `p`, without following a symlink.
fn lstat(p: &Path) -> Result<Option<std::fs::Metadata>, ApplyError> {
    match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ApplyError::Io(e)),
    }
}

/// Walks `segments` down from `base`, refusing a symlink or a non-folder on the way; missing
/// folders are created when `create`.
fn descend(
    base: &Path,
    segments: &[&str],
    path: &str,
    create: bool,
) -> Result<Option<PathBuf>, ApplyError> {
    let mut at = base.to_owned();
    for s in segments {
        at.push(s);
        match lstat(&at)? {
            Some(m) if m.file_type().is_symlink() => {
                return Err(refused(path, "passes through a symlink"));
            }
            Some(m) if !m.is_dir() => {
                return Err(refused(path, format!("passes through the file `{s}`")));
            }
            Some(_) => {}
            None if create => std::fs::create_dir(&at).map_err(ApplyError::Io)?,
            None => return Ok(None),
        }
    }
    Ok(Some(at))
}

/// Applies `overlays`, in order, under `root_dir` of the checkout at `checkout`.
///
/// # Errors
/// [`ApplyError::Refused`] for an overlay the checkout cannot take (a path through or onto a
/// symlink, a create over an existing file, a replace or delete of a missing one); I/O failures.
pub fn apply(
    checkout: &Path,
    root_dir: &str,
    overlays: &[ResolvedOverlay],
) -> Result<(), ApplyError> {
    let root_segments: Vec<&str> = if root_dir.trim_matches('/').is_empty() {
        Vec::new()
    } else {
        segments(root_dir.trim_matches('/')).map_err(|why| refused(root_dir, why))?
    };
    let root = descend(checkout, &root_segments, root_dir, false)?
        .ok_or_else(|| refused(root_dir, "is not in the checkout (root_dir)"))?;
    for o in overlays {
        let parts = segments(&o.path).map_err(|why| refused(&o.path, why))?;
        let Some((name, parents)) = parts.split_last() else {
            return Err(refused(&o.path, "is empty"));
        };
        let creating = o.op == OverlayOp::Create;
        let Some(dir) = descend(&root, parents, &o.path, creating)? else {
            return Err(refused(&o.path, "does not exist: use create"));
        };
        let target = dir.join(name);
        let existing = lstat(&target)?;
        if existing
            .as_ref()
            .is_some_and(|m| m.file_type().is_symlink())
        {
            return Err(refused(&o.path, "is a symlink"));
        }
        if existing.as_ref().is_some_and(std::fs::Metadata::is_dir) {
            return Err(refused(&o.path, "is a folder"));
        }
        match (o.op, existing.is_some()) {
            (OverlayOp::Create, true) => {
                return Err(refused(&o.path, "already exists: use replace"));
            }
            (OverlayOp::Replace | OverlayOp::Delete, false) => {
                return Err(refused(&o.path, "does not exist: use create"));
            }
            (OverlayOp::Delete, true) => std::fs::remove_file(&target).map_err(ApplyError::Io)?,
            (OverlayOp::Create, false) => {
                use std::io::Write as _;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(ApplyError::Io)?;
                f.write_all(o.content.as_deref().unwrap_or_default())
                    .map_err(ApplyError::Io)?;
            }
            (OverlayOp::Replace, true) => {
                std::fs::write(&target, o.content.as_deref().unwrap_or_default())
                    .map_err(ApplyError::Io)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{ApplyError, Overlay, OverlayOp, ResolvedOverlay, apply, fingerprint, problems};

    fn o(path: &str, op: OverlayOp, content: Option<&str>) -> ResolvedOverlay {
        ResolvedOverlay {
            path: path.into(),
            op,
            content: content.map(|c| c.as_bytes().to_vec()),
        }
    }

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let name = format!(
                "one-overlay-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let d = std::env::temp_dir().join(name);
            std::fs::create_dir_all(d.join("app/config")).unwrap();
            std::fs::write(d.join("app/config/app.toml"), "port = 80\n").unwrap();
            std::fs::write(d.join("app/README.md"), "hi\n").unwrap();
            Self(d)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A symlink, when this system lets the test make one (Windows needs a privilege).
    fn symlink(target: &str, link: &std::path::Path, dir: bool) -> bool {
        #[cfg(unix)]
        {
            let _ = dir;
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            if dir {
                std::os::windows::fs::symlink_dir(target, link).is_ok()
            } else {
                std::os::windows::fs::symlink_file(target, link).is_ok()
            }
        }
    }

    fn reason(e: ApplyError) -> String {
        match e {
            ApplyError::Refused { why, .. } => why,
            ApplyError::Io(e) => panic!("I/O: {e}"),
        }
    }

    /// A-H08-14: overlays apply in order under the root directory.
    #[test]
    fn overlays_create_replace_and_delete_under_the_root_directory() {
        let t = Tmp::new();
        apply(
            &t.0,
            "app",
            &[
                o("config/app.toml", OverlayOp::Replace, Some("port = 8080\n")),
                o("config/extra/new.env", OverlayOp::Create, Some("A=1\n")),
                o("README.md", OverlayOp::Delete, None),
            ],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(t.0.join("app/config/app.toml")).unwrap(),
            "port = 8080\n"
        );
        assert_eq!(
            std::fs::read_to_string(t.0.join("app/config/extra/new.env")).unwrap(),
            "A=1\n"
        );
        assert!(!t.0.join("app/README.md").exists());
    }

    #[test]
    fn an_overlay_that_does_not_fit_the_checkout_is_refused_by_name() {
        let t = Tmp::new();
        let cases = [
            (
                o("README.md", OverlayOp::Create, Some("x")),
                "already exists",
            ),
            (
                o("missing.txt", OverlayOp::Replace, Some("x")),
                "does not exist",
            ),
            (o("missing.txt", OverlayOp::Delete, None), "does not exist"),
            (o("config", OverlayOp::Replace, Some("x")), "is a folder"),
            (
                o("README.md/x", OverlayOp::Create, Some("x")),
                "passes through the file",
            ),
            (
                o("../escape", OverlayOp::Create, Some("x")),
                "leaves the root directory",
            ),
            (
                o("/etc/passwd", OverlayOp::Replace, Some("x")),
                "is absolute",
            ),
            (
                o(".git/hooks/post-checkout", OverlayOp::Create, Some("x")),
                "inside `.git`",
            ),
        ];
        for (overlay, why) in cases {
            let got = reason(apply(&t.0, "app", &[overlay]).unwrap_err());
            assert!(got.contains(why), "{got} / {why}");
        }
        assert!(reason(apply(&t.0, "nope", &[]).unwrap_err()).contains("root_dir"));
    }

    /// A-H08-14: a path through or onto a symlink is refused, even one the repository holds
    /// (skipped where the system will not make a symlink for the test).
    #[test]
    fn symlinked_paths_are_refused() {
        let t = Tmp::new();
        let outside = Tmp::new();
        let link = t.0.join("app/linked");
        if !symlink(&outside.0.to_string_lossy(), &link, true) {
            // No symlink privilege on this system (Windows without it): nothing to check.
            return;
        }
        let got = reason(
            apply(
                &t.0,
                "app",
                &[o("linked/evil", OverlayOp::Create, Some("x"))],
            )
            .unwrap_err(),
        );
        assert!(got.contains("symlink"), "{got}");
        assert!(!outside.0.join("evil").exists());
        assert!(
            reason(apply(&t.0, "app/linked", &[]).unwrap_err()).contains("symlink"),
            "a root_dir through a symlink"
        );
        let file_link = t.0.join("app/target.txt");
        if symlink("README.md", &file_link, false) {
            let got = reason(
                apply(
                    &t.0,
                    "app",
                    &[o("target.txt", OverlayOp::Replace, Some("x"))],
                )
                .unwrap_err(),
            );
            assert!(got.contains("is a symlink"), "{got}");
        }
    }

    /// A-H08-14: overlays change the fingerprint; none leaves it alone.
    #[test]
    fn the_fingerprint_follows_every_overlay() {
        assert_eq!(fingerprint(&[]), None);
        let a = fingerprint(&[o("a.toml", OverlayOp::Create, Some("x"))]).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(
            fingerprint(&[o("a.toml", OverlayOp::Create, Some("x"))]).unwrap(),
            a,
            "deterministic"
        );
        for other in [
            vec![o("a.toml", OverlayOp::Create, Some("y"))],
            vec![o("b.toml", OverlayOp::Create, Some("x"))],
            vec![o("a.toml", OverlayOp::Replace, Some("x"))],
            vec![
                o("a.toml", OverlayOp::Create, Some("x")),
                o("b", OverlayOp::Delete, None),
            ],
        ] {
            assert_ne!(fingerprint(&other).unwrap(), a);
        }
    }

    #[test]
    fn a_list_is_checked_on_its_own() {
        let ov = |path: &str, op: OverlayOp, file: Option<&str>, content: Option<&str>| Overlay {
            path: path.into(),
            op,
            file: file.map(Into::into),
            content: content.map(Into::into),
        };
        assert_eq!(
            problems(&[
                ov("a.toml", OverlayOp::Create, None, Some("x")),
                ov(
                    "b.env",
                    OverlayOp::Replace,
                    Some("var_01HZY0000000000000000000AB"),
                    None
                ),
                ov("c", OverlayOp::Delete, None, None),
            ]),
            Vec::<(usize, &str, String)>::new()
        );
        let got = problems(&[
            ov("../x", OverlayOp::Create, None, Some("x")),
            ov("a", OverlayOp::Delete, None, Some("x")),
            ov("b", OverlayOp::Create, None, None),
            ov("c", OverlayOp::Create, Some("secret_1"), None),
            ov("a", OverlayOp::Create, None, Some("x")),
        ]);
        let fields: Vec<(usize, &str)> = got.iter().map(|(i, f, _)| (*i, *f)).collect();
        assert_eq!(
            fields,
            [(0, "path"), (1, ""), (2, ""), (3, "file"), (4, "path")]
        );
        assert_eq!(
            ResolvedOverlay::inline(&ov("a", OverlayOp::Create, None, Some("x"))).unwrap(),
            o("a", OverlayOp::Create, Some("x"))
        );
        assert!(
            ResolvedOverlay::inline(&ov(
                "a",
                OverlayOp::Create,
                Some("var_01HZY0000000000000000000AB"),
                None
            ))
            .is_none()
        );
    }
}
