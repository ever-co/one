//! The node agent's side of a scan: probes, refiners, and the set a binary composes.
//!
//! A [`Probe`] reads one thing on a host and reports items; it never changes anything. A
//! [`Refiner`] then sees every probe's items together and adds what no single probe can know:
//! which container holds which port, which site routes to which service, what a thing is for.
//! A [`ProbeSet`] is the list a binary was built with; a [`Scanner`] runs it.
//!
//! Probes read the host through a [`Host`]: its files under a root directory (the host's `/`, or
//! the directory the agent's packaging mounts it at, read-only) and the container engine's
//! socket. Fixtures of the tests are directories, so a probe is tested without a server.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::inventory::{Inventory, Item};

/// The largest file a probe reads, in bytes. Larger files are read up to this size.
pub const MAX_FILE: u64 = 1024 * 1024;

/// The most entries of one directory a probe sees.
pub const MAX_ENTRIES: usize = 2_000;

/// How many symbolic links one path may cross.
const MAX_HOPS: usize = 16;

/// A host as probes read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// The host's root directory as this process sees it.
    pub root: PathBuf,
    /// The container engine's API socket as this process sees it, when there may be one.
    pub engine_socket: Option<PathBuf>,
}

impl Host {
    /// The host whose root is mounted at `root`, without a container engine.
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            engine_socket: None,
        }
    }

    /// The same host with the engine socket at `socket`.
    #[must_use]
    pub fn with_engine(mut self, socket: impl Into<PathBuf>) -> Self {
        self.engine_socket = Some(socket.into());
        self
    }

    /// Where the host's `path` is for this process, with every symbolic link on the way resolved
    /// **inside the root**: a link to `/etc/x` on the host is `<root>/etc/x` here, and no link
    /// leads outside the root. `None` when the path does not exist or loops.
    #[must_use]
    pub fn resolve(&self, path: &str) -> Option<PathBuf> {
        let mut pending: Vec<String> = components(path);
        pending.reverse();
        let mut inside: Vec<String> = Vec::new();
        let mut hops = 0;
        while let Some(part) = pending.pop() {
            if part == ".." {
                inside.pop();
                continue;
            }
            inside.push(part);
            let here = self.join(&inside);
            let Ok(meta) = std::fs::symlink_metadata(&here) else {
                return None;
            };
            if meta.file_type().is_symlink() {
                hops += 1;
                if hops > MAX_HOPS {
                    return None;
                }
                let target = std::fs::read_link(&here).ok()?;
                inside.pop();
                if target.is_absolute() || target.has_root() {
                    inside.clear();
                }
                let mut parts = components(&target.to_string_lossy());
                parts.reverse();
                pending.extend(parts);
            }
        }
        Some(self.join(&inside))
    }

    fn join(&self, parts: &[String]) -> PathBuf {
        let mut path = self.root.clone();
        for part in parts {
            path.push(part);
        }
        path
    }

    /// The text of the host's file `path`, up to [`MAX_FILE`] bytes; bytes that are not UTF-8 are
    /// replaced. `None` when it is not a readable file.
    #[must_use]
    pub fn read(&self, path: &str) -> Option<String> {
        self.read_bytes(path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The first [`MAX_FILE`] bytes of the host's file `path`.
    #[must_use]
    pub fn read_bytes(&self, path: &str) -> Option<Vec<u8>> {
        use std::io::Read as _;
        let resolved = self.resolve(path)?;
        if !resolved.is_file() {
            return None;
        }
        let file = std::fs::File::open(resolved).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_FILE).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    /// The names in the host's directory `path`, sorted, at most [`MAX_ENTRIES`]. Empty when it
    /// is not a readable directory.
    #[must_use]
    pub fn list(&self, path: &str) -> Vec<String> {
        let Some(resolved) = self.resolve(path) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(resolved) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .take(MAX_ENTRIES)
            .collect();
        names.sort();
        names
    }

    /// Whether the host's `path` is a directory.
    #[must_use]
    pub fn is_dir(&self, path: &str) -> bool {
        self.resolve(path).is_some_and(|p| p.is_dir())
    }

    /// Whether the host's `path` is a file.
    #[must_use]
    pub fn is_file(&self, path: &str) -> bool {
        self.resolve(path).is_some_and(|p| p.is_file())
    }

    /// Where the host's symbolic link `path` points, as the host names it (not resolved).
    #[must_use]
    pub fn link_target(&self, path: &str) -> Option<String> {
        let parts = components(path);
        let (last, parents) = parts.split_last()?;
        let parent = self.resolve(&format!("/{}", parents.join("/")))?;
        std::fs::read_link(parent.join(last))
            .ok()
            .map(|target| target.to_string_lossy().replace('\\', "/"))
    }
}

/// The normal components of a host path, with `..` kept for the resolver.
fn components(path: &str) -> Vec<String> {
    Path::new(&path.replace('\\', "/"))
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            Component::ParentDir => Some("..".to_owned()),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
        .collect()
}

/// Why a probe reported nothing, in words (`.0`).
///
/// Made with [`Skip::because`], what the probe reads is not at this place (no container engine
/// socket, no unit directory): not a failure, and the scan reports the probe `skipped`. Made with
/// [`Skip::unanswered`], what it reads is at this place but did not answer (an engine whose socket
/// is there and that does not answer or list its containers, as while it restarts): the scan
/// reports the probe `failed`, so nothing it would have found is taken as absent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Skip(pub String, bool);

impl Skip {
    /// What the probe reads is not at this place, because `why`.
    #[must_use]
    pub fn because(why: impl Into<String>) -> Self {
        Self(why.into(), false)
    }

    /// What the probe reads is at this place but did not answer, because `why`.
    #[must_use]
    pub fn unanswered(why: impl Into<String>) -> Self {
        Self(why.into(), true)
    }

    /// Whether what the probe reads is at this place but did not answer ([`Skip::unanswered`]).
    #[must_use]
    pub const fn is_unanswered(&self) -> bool {
        self.1
    }
}

/// Reads one thing on a host.
///
/// A probe **only reads**. It builds items with [`Item::new`], passes anything that may hold a
/// credential through [`crate::redact`], and leaves fingerprints to the scanner.
#[async_trait]
pub trait Probe: Send + Sync {
    /// The probe's id (`engine`, `units`, `listeners`, `sites.nginx`): a command name's shape.
    fn id(&self) -> &'static str;

    /// The probe's version. Raise it when the probe finds more or names things differently.
    fn version(&self) -> u32 {
        1
    }

    /// What the probe found. `Err` when what it reads is not there ([`Skip::because`]) or is
    /// there and did not answer ([`Skip::unanswered`]).
    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip>;
}

/// Works on every probe's items together: adds links, roles and derived items.
pub trait Refiner: Send + Sync {
    /// The refiner's id.
    fn id(&self) -> &'static str;

    /// Refines `items` in place. It may add items and links and set roles; it does not remove
    /// what a probe found.
    fn refine(&self, items: &mut Vec<Item>);
}

/// The probes and refiners a binary was built with, in the order they run.
#[derive(Clone, Default)]
pub struct ProbeSet {
    probes: Vec<Arc<dyn Probe>>,
    refiners: Vec<Arc<dyn Refiner>>,
}

impl std::fmt::Debug for ProbeSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeSet")
            .field("probes", &self.ids())
            .field(
                "refiners",
                &self.refiners.iter().map(|r| r.id()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ProbeSet {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The set with `probe` added. A probe whose id is already in the set replaces it.
    #[must_use]
    pub fn with(mut self, probe: Arc<dyn Probe>) -> Self {
        self.probes.retain(|have| have.id() != probe.id());
        self.probes.push(probe);
        self
    }

    /// The set with `refiner` added. A refiner whose id is already in the set replaces it.
    #[must_use]
    pub fn refined_by(mut self, refiner: Arc<dyn Refiner>) -> Self {
        self.refiners.retain(|have| have.id() != refiner.id());
        self.refiners.push(refiner);
        self
    }

    /// The set with everything of `other` added after it.
    #[must_use]
    pub fn merge(mut self, other: Self) -> Self {
        for probe in other.probes {
            self = self.with(probe);
        }
        for refiner in other.refiners {
            self = self.refined_by(refiner);
        }
        self
    }

    /// The probes, in order.
    #[must_use]
    pub fn probes(&self) -> &[Arc<dyn Probe>] {
        &self.probes
    }

    /// The refiners, in order.
    #[must_use]
    pub fn refiners(&self) -> &[Arc<dyn Refiner>] {
        &self.refiners
    }

    /// The probes' ids, in order.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.probes.iter().map(|probe| probe.id()).collect()
    }
}

/// What a scan is asked to do.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScanRequest {
    /// Run only these probes; empty runs every probe of the set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<String>,
    /// The whole scan's time budget in milliseconds; the scanner's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_ms: Option<u64>,
    /// Asks for a later page of a scan that was already run instead of a new scan
    /// ([`crate::page`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<crate::page::PageRef>,
    /// The [`Inventory::digest`](crate::inventory::Inventory::digest) of the last scan the asker
    /// stored from this place (spec 080 decision 13): a place whose new scan has the same digest
    /// may answer "unchanged", leaving the items out
    /// ([`Inventory::unchanged`](crate::inventory::Inventory::unchanged)). `None` asks for the
    /// items; a scanner that does not know the field sends them anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known: Option<String>,
}

impl ScanRequest {
    /// Whether the request asks for the probe `id`.
    #[must_use]
    pub fn wants(&self, id: &str) -> bool {
        self.probes.is_empty() || self.probes.iter().any(|wanted| wanted == id)
    }
}

/// Runs scans. The node agent's `inventory.scan` command calls it.
#[async_trait]
pub trait Scanner: Send + Sync {
    /// The ids of the probes this scanner runs.
    fn probes(&self) -> Vec<String>;

    /// Scans now. A scan never fails as a whole: a probe that could not run is in the
    /// inventory's probe reports.
    async fn scan(&self, request: &ScanRequest) -> Inventory;
}

/// What says when a host changed between scans (spec 080): the container engine's event stream. The
/// node agent opens it and tells One of each change ([`crate::CHANGED_EVENT`]); One then scans the
/// place. It is never a scan itself.
#[async_trait]
pub trait Watch: Send + Sync {
    /// Opens the feed of changes; `Err` says why it cannot be opened.
    async fn open(&self) -> Result<Box<dyn Feed>, NotWatched>;
}

/// An open feed of changes ([`Watch::open`]).
#[async_trait]
pub trait Feed: Send {
    /// Waits for the next change: `false` once the feed has ended (closed or broken). A call
    /// dropped before it answers loses nothing: the next call goes on where it stopped.
    async fn next(&mut self) -> bool;
}

/// Why a feed of changes could not be opened ([`Watch::open`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotWatched {
    /// There is no engine socket: no engine on this host, or not yet.
    #[error("there is no engine socket on this host")]
    Absent,
    /// This process may not open it (the engine socket's permissions).
    #[error("this process may not open the engine's socket")]
    Denied,
    /// Nothing answers there, or not in time.
    #[error("nothing answers on the engine's socket")]
    Silent,
    /// Something answered, without a feed: an engine too old for its event stream, or one that
    /// refuses it (the status it answered with).
    #[error("the engine answered its event stream with {0}")]
    Refused(String),
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::{Host, Probe, ProbeSet, Refiner, ScanRequest, Skip};
    use crate::inventory::Item;

    fn fixture(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ever-one-discovery-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_host_reads_files_and_lists_directories_under_its_root() {
        let root = fixture("read");
        std::fs::create_dir_all(root.join("etc/app")).unwrap();
        std::fs::write(root.join("etc/app/b.conf"), "b").unwrap();
        std::fs::write(root.join("etc/app/a.conf"), "a").unwrap();
        let host = Host::at(&root);
        assert_eq!(host.read("/etc/app/a.conf").as_deref(), Some("a"));
        assert_eq!(host.read("etc/app/a.conf").as_deref(), Some("a"));
        assert_eq!(host.list("/etc/app"), vec!["a.conf", "b.conf"]);
        assert!(host.is_dir("/etc/app") && host.is_file("/etc/app/a.conf"));
        assert_eq!(host.read("/etc/app/missing"), None);
        assert_eq!(host.read("/etc/app"), None, "a directory is not a file");
        assert_eq!(host.list("/nope"), [] as [String; 0]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dot_dot_cannot_leave_the_root() {
        let root = fixture("dotdot");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/passwd"), "inside").unwrap();
        let host = Host::at(&root);
        assert_eq!(host.read("/../../../etc/passwd").as_deref(), Some("inside"));
        assert_eq!(
            host.read("/etc/../../etc/passwd").as_deref(),
            Some("inside")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_resolve_inside_the_root_even_when_they_are_absolute() {
        let root = fixture("links");
        std::fs::create_dir_all(root.join("etc/nginx/sites-available")).unwrap();
        std::fs::create_dir_all(root.join("etc/nginx/sites-enabled")).unwrap();
        std::fs::write(root.join("etc/nginx/sites-available/shop"), "server {}").unwrap();
        // As on a real host: an absolute link, which outside the host would point at this
        // process's own `/etc`.
        std::os::unix::fs::symlink(
            "/etc/nginx/sites-available/shop",
            root.join("etc/nginx/sites-enabled/shop"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../sites-available/shop",
            root.join("etc/nginx/sites-enabled/rel"),
        )
        .unwrap();
        std::os::unix::fs::symlink("/etc/nginx/loop", root.join("etc/nginx/loop")).unwrap();
        let host = Host::at(&root);
        assert_eq!(
            host.read("/etc/nginx/sites-enabled/shop").as_deref(),
            Some("server {}")
        );
        assert_eq!(
            host.read("/etc/nginx/sites-enabled/rel").as_deref(),
            Some("server {}")
        );
        assert_eq!(host.read("/etc/nginx/loop"), None, "a loop ends");
        assert_eq!(
            host.link_target("/etc/nginx/sites-enabled/shop").as_deref(),
            Some("/etc/nginx/sites-available/shop")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    struct Fixed(&'static str);

    #[async_trait]
    impl Probe for Fixed {
        fn id(&self) -> &'static str {
            self.0
        }
        async fn scan(&self, _host: &Host) -> Result<Vec<Item>, Skip> {
            Ok(vec![Item::new("unit", self.0, self.0)])
        }
    }

    struct Noop;

    impl Refiner for Noop {
        fn id(&self) -> &'static str {
            "noop"
        }
        fn refine(&self, _items: &mut Vec<Item>) {}
    }

    #[test]
    fn a_probe_set_keeps_order_and_one_probe_per_id() {
        let set = ProbeSet::new()
            .with(Arc::new(Fixed("a")))
            .with(Arc::new(Fixed("b")))
            .with(Arc::new(Fixed("a")))
            .refined_by(Arc::new(Noop))
            .refined_by(Arc::new(Noop));
        assert_eq!(
            set.ids(),
            vec!["b", "a"],
            "a replaced probe moves to the end"
        );
        assert_eq!(set.refiners().len(), 1);
        let merged = ProbeSet::new().with(Arc::new(Fixed("c"))).merge(set);
        assert_eq!(merged.ids(), vec!["c", "b", "a"]);
    }

    #[test]
    fn a_request_without_names_wants_every_probe() {
        let all = ScanRequest::default();
        assert!(all.wants("engine") && all.wants("units"));
        let some: ScanRequest = serde_json::from_str(r#"{"probes":["engine"]}"#).unwrap();
        assert!(some.wants("engine") && !some.wants("units"));
        assert_eq!(serde_json::to_string(&all).unwrap(), "{}");
    }
}
