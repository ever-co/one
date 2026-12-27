//! Bind volumes on the node (spec 034 / H13 decision 12).
//!
//! One checked the declared host path at plan; the node checks it again, because only the node
//! sees its own filesystem. The path (and its `sub_path`) is resolved step by step inside the host
//! root, so a link's absolute target starts again at the host's root and a `..` in a link stops
//! there, never at the container's. The declared and the resolved path must both stay out of
//! decision 12's list, the engine's data root (where every named volume lives, so a bind volume
//! never reaches another volume's data), the engine's socket and the agent's own state. A path
//! that does not exist is refused: the engine would otherwise create it, owned by root. The
//! engine mounts the resolved path, so the link that was checked is the one followed.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use ever_one_node_proto::runtime::VolumeMountSpec;
use ever_one_node_proto::volume::bind_denied;

use crate::engine::Engine;

/// The most links one host path resolves through (Linux's own limit).
pub const MAX_LINKS: usize = 40;

/// How the node sees the host for bind volumes.
#[derive(Debug, Clone)]
pub struct HostPaths {
    /// Where the host's root is seen (`/` for the binary packaging, the read-only host root in
    /// the container packaging).
    pub root: PathBuf,
    /// The node's own places no bind volume reaches beyond decision 12's list: its engine's
    /// socket and its state directory. The engine's data root is asked at each check.
    pub deny: Vec<String>,
}

impl Default for HostPaths {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/"),
            deny: Vec::new(),
        }
    }
}

/// The steps of `path` that count: no empty ones and no `.`.
fn steps(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_owned)
        .collect()
}

/// `path` with every link resolved inside the host seen at `root`, as the host sees it.
///
/// # Errors
/// What a person reads: the path is not absolute, has a `..` step, a step does not exist or
/// cannot be read, or it goes through more than [`MAX_LINKS`] links.
pub fn resolve(root: &Path, path: &str) -> Result<String, String> {
    if !path.starts_with('/') {
        return Err(format!("the host path `{path}` is not an absolute path"));
    }
    let mut todo: VecDeque<String> = steps(path).into();
    if todo.iter().any(|s| s == "..") {
        return Err(format!("the host path `{path}` has a `..` step"));
    }
    let mut done: Vec<String> = Vec::new();
    let mut links = 0;
    while let Some(step) = todo.pop_front() {
        if step == ".." {
            // Only a link's target gets here; the host's root is as far up as it goes.
            done.pop();
            continue;
        }
        done.push(step);
        let here = root.join(done.join("/"));
        let meta = std::fs::symlink_metadata(&here).map_err(|e| {
            let at = format!("/{}", done.join("/"));
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("the host path `{at}` does not exist on this server")
            } else {
                format!("the host path `{at}` cannot be read on this server: {e}")
            }
        })?;
        if !meta.file_type().is_symlink() {
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(format!(
                "the host path `{path}` goes through more than {MAX_LINKS} links"
            ));
        }
        let target = std::fs::read_link(&here)
            .map_err(|e| format!("the link `/{}` cannot be read: {e}", done.join("/")))?;
        let target = target
            .to_str()
            .ok_or_else(|| format!("a link on the host path `{path}` is not UTF-8"))?
            .to_owned();
        done.pop();
        if target.starts_with('/') {
            done.clear();
        }
        let mut next: VecDeque<String> = steps(&target).into();
        next.extend(todo.drain(..));
        todo = next;
    }
    Ok(format!("/{}", done.join("/")))
}

/// The host path the engine mounts for `mount`, a bind volume's mount: its `host_path` and
/// `sub_path`, checked as declared and again resolved (see the module).
///
/// # Errors
/// What a person reads, naming the path and the rule.
pub async fn source(
    engine: &dyn Engine,
    host: &HostPaths,
    mount: &VolumeMountSpec,
) -> Result<String, String> {
    let Some(base) = mount.host_path.as_deref() else {
        return Err(format!("`{}` is not a bind volume", mount.name));
    };
    let wanted = match mount.sub_path.as_deref() {
        None => base.to_owned(),
        Some(sub) => {
            if sub.starts_with('/') || steps(sub).is_empty() {
                return Err(format!(
                    "the sub_path `{sub}` is not a relative path below the host path"
                ));
            }
            format!("{}/{sub}", base.trim_end_matches('/'))
        }
    };
    if !wanted.starts_with('/') {
        return Err(format!("the host path `{wanted}` is not an absolute path"));
    }
    if steps(&wanted).iter().any(|s| s == "..") {
        return Err(format!("the host path `{wanted}` has a `..` step"));
    }
    // Without the engine's data root, no path can be told apart from other volumes' data.
    let data_root = engine.data_root().await.map_err(|e| {
        format!("the engine's data root is unknown ({e}), so no host path is mounted")
    })?;
    let mut deny: Vec<&str> = host.deny.iter().map(String::as_str).collect();
    deny.extend(data_root.as_deref());
    let declared = format!("/{}", steps(&wanted).join("/"));
    if let Some(why) = bind_denied(&declared, &deny) {
        return Err(why);
    }
    let resolved = resolve(&host.root, &wanted)?;
    if let Some(why) = bind_denied(&resolved, &deny) {
        return Err(format!("{why}: `{declared}` leads there through a link"));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{FAKE_DATA_ROOT, FakeEngine};

    /// A host root in a fresh temporary directory, with `/srv/app/data` in it.
    fn host() -> HostPaths {
        let root = std::env::temp_dir().join(format!("ever-one-bind-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(root.join("srv/app/data")).unwrap();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        HostPaths {
            root,
            deny: vec!["/opt/ever-agent".to_owned()],
        }
    }

    fn bind(host_path: &str, sub_path: Option<&str>) -> VolumeMountSpec {
        VolumeMountSpec {
            name: "host".into(),
            path: "/data".into(),
            host_path: Some(host_path.into()),
            sub_path: sub_path.map(str::to_owned),
            ..VolumeMountSpec::default()
        }
    }

    #[tokio::test]
    async fn an_existing_allowed_path_is_mounted_as_resolved() {
        let host = host();
        let engine = FakeEngine::default();
        assert_eq!(
            source(&engine, &host, &bind("/srv/app/", Some("./data"))).await,
            Ok("/srv/app/data".to_owned())
        );
        assert_eq!(
            source(&engine, &host, &bind("//srv/./app", None)).await,
            Ok("/srv/app".to_owned())
        );
    }

    #[tokio::test]
    async fn denied_missing_and_climbing_paths_are_refused() {
        let host = host();
        let engine = FakeEngine::default();
        for (path, sub, why) in [
            ("/etc", None, "may not be bind-mounted"),
            ("/srv", Some("../etc"), "`..`"),
            ("/srv/missing", None, "does not exist"),
            ("/opt/ever-agent/state", None, "under `/opt/ever-agent`"),
            (FAKE_DATA_ROOT, None, "may not be bind-mounted"),
            ("srv", None, "not an absolute path"),
            ("/srv", Some("/etc"), "not a relative path"),
        ] {
            let refused = source(&engine, &host, &bind(path, sub)).await.unwrap_err();
            assert!(refused.contains(why), "{path} {sub:?}: {refused}");
        }
        // A volume that is not a bind volume has no host path to mount.
        let named = VolumeMountSpec {
            name: "ever-res_1".into(),
            path: "/data".into(),
            ..VolumeMountSpec::default()
        };
        assert!(source(&engine, &host, &named).await.is_err());
    }

    /// A link is followed inside the host root: an absolute target starts again at the host's
    /// root, a relative one climbs no higher than it, and a denied place reached through a link
    /// is refused with the path that led there.
    #[cfg(unix)]
    #[tokio::test]
    async fn links_resolve_inside_the_host_root_and_cannot_escape() {
        use std::os::unix::fs::symlink;
        let host = host();
        let engine = FakeEngine::default();
        let at = |p: &str| host.root.join(p);
        symlink("/etc", at("srv/to-etc")).unwrap();
        symlink("../../../../../etc", at("srv/app/climb")).unwrap();
        symlink("app/data", at("srv/current")).unwrap();
        symlink("/srv/loop-b", at("srv/loop-a")).unwrap();
        symlink("/srv/loop-a", at("srv/loop-b")).unwrap();
        for path in ["/srv/to-etc", "/srv/app/climb", "/srv/to-etc/passwd"] {
            let refused = source(&engine, &host, &bind(path, None)).await.unwrap_err();
            assert!(
                refused.contains("through a link") || refused.contains("does not exist"),
                "{path}: {refused}"
            );
        }
        let refused = source(&engine, &host, &bind("/srv/to-etc", None))
            .await
            .unwrap_err();
        assert!(
            refused.contains("`/etc`") && refused.contains("`/srv/to-etc` leads there"),
            "{refused}"
        );
        let looped = source(&engine, &host, &bind("/srv/loop-a", None))
            .await
            .unwrap_err();
        assert!(looped.contains("links"), "{looped}");
        // Control: a link to an allowed place mounts where it leads.
        assert_eq!(
            source(&engine, &host, &bind("/srv/current", None)).await,
            Ok("/srv/app/data".to_owned())
        );
    }
}
