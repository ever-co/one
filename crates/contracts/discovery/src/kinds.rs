//! Item kinds: what a scan can find, and the [`ItemKinds`] slot plugins register theirs into.
//!
//! A kind is an id, the words a person reads, and what adopting an item of it unlocks. The
//! built-in kinds cover a Linux server; a plugin that scans something else (a cluster, an account
//! at a provider) registers the kinds it reports. An inventory may carry an item whose kind
//! nobody registered: it is kept and shown under its id, and cannot be adopted.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use crate::adopt::Verb;

/// A container of a container engine.
pub const CONTAINER: &str = "container";
/// Containers that were started together from one file (a Compose project).
pub const STACK: &str = "stack";
/// A service of the host's service manager.
pub const UNIT: &str = "unit";
/// A long-running process that is neither a container nor a unit (started by a process manager
/// or by hand).
pub const PROCESS: &str = "process";
/// A listening socket.
pub const LISTENER: &str = "listener";
/// A virtual host of a reverse proxy or web server.
pub const SITE: &str = "site";
/// A TLS certificate on disk.
pub const CERTIFICATE: &str = "certificate";
/// A scheduled command (a crontab line, a timer).
pub const SCHEDULE: &str = "schedule";
/// A named volume of a container engine.
pub const VOLUME: &str = "volume";
/// A network of a container engine.
pub const NETWORK: &str = "network";
/// A database server (found through the container, unit or process that runs it).
pub const DATABASE: &str = "database";

/// Whether `id` is a well-formed kind id: lower-case words of letters, digits and `_`, joined by
/// dots (`container`, `k8s.workload`, `cloud.server`), at most 64 characters.
#[must_use]
pub fn valid_kind(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.split('.').all(|word| {
            let mut chars = word.chars();
            chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

/// One item kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindSpec {
    /// The id on the wire.
    pub id: &'static str,
    /// One of them, as a person reads it ("Container").
    pub title: &'static str,
    /// Several of them ("Containers").
    pub plural: &'static str,
    /// What it is, in one sentence.
    pub description: &'static str,
    /// A person can adopt an item of this kind. Kinds that only describe other items (a
    /// listener, a network) are not adoptable on their own.
    pub adoptable: bool,
    /// What an adopted item of this kind can be asked to do in place. A source may support
    /// fewer; the plan a person confirms lists what this item at this source really supports.
    pub verbs: &'static [Verb],
    /// The facts a list shows next to the name, in order.
    pub summary: &'static [&'static str],
}

const RUNNABLE: &[Verb] = &[
    Verb::Status,
    Verb::Logs,
    Verb::Start,
    Verb::Stop,
    Verb::Restart,
    Verb::Exec,
];

/// The kinds a scan of a Linux server reports.
pub const BUILTIN: &[KindSpec] = &[
    KindSpec {
        id: CONTAINER,
        title: "Container",
        plural: "Containers",
        description: "A container of the server's container engine.",
        adoptable: true,
        verbs: RUNNABLE,
        summary: &["image", "ports"],
    },
    KindSpec {
        id: STACK,
        title: "Stack",
        plural: "Stacks",
        description: "Containers that were started together from one Compose file.",
        adoptable: true,
        verbs: &[
            Verb::Status,
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart,
        ],
        summary: &["services", "working_dir"],
    },
    KindSpec {
        id: UNIT,
        title: "Service",
        plural: "Services",
        description: "A service of the server's service manager.",
        adoptable: true,
        verbs: &[
            Verb::Status,
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart,
            Verb::Reload,
        ],
        summary: &["exec", "user"],
    },
    KindSpec {
        id: PROCESS,
        title: "Process",
        plural: "Processes",
        description: "A long-running process outside a container and outside the service manager.",
        adoptable: true,
        verbs: &[Verb::Status],
        summary: &["command", "manager"],
    },
    KindSpec {
        id: SITE,
        title: "Site",
        plural: "Sites",
        description: "A virtual host of a reverse proxy or web server.",
        adoptable: true,
        verbs: &[Verb::Status],
        summary: &["names", "upstreams", "proxy"],
    },
    KindSpec {
        id: DATABASE,
        title: "Database",
        plural: "Databases",
        description: "A database server, found through what runs it.",
        adoptable: true,
        verbs: &[Verb::Status, Verb::Backup],
        summary: &["engine", "version"],
    },
    KindSpec {
        id: SCHEDULE,
        title: "Schedule",
        plural: "Schedules",
        description: "A command the server runs on a schedule.",
        adoptable: true,
        verbs: &[Verb::Status],
        summary: &["when", "command"],
    },
    KindSpec {
        id: CERTIFICATE,
        title: "Certificate",
        plural: "Certificates",
        description: "A TLS certificate on the server's disk.",
        adoptable: false,
        verbs: &[],
        summary: &["names", "not_after"],
    },
    KindSpec {
        id: LISTENER,
        title: "Open port",
        plural: "Open ports",
        description: "A socket something on the server listens on.",
        adoptable: false,
        verbs: &[],
        summary: &["address", "port", "scope"],
    },
    KindSpec {
        id: VOLUME,
        title: "Volume",
        plural: "Volumes",
        description: "A named volume of the container engine.",
        adoptable: false,
        verbs: &[],
        summary: &["driver", "mountpoint"],
    },
    KindSpec {
        id: NETWORK,
        title: "Network",
        plural: "Networks",
        description: "A network of the container engine.",
        adoptable: false,
        verbs: &[],
        summary: &["driver", "subnet"],
    },
];

/// The slot item kinds are registered into. Cloning shares the same registry.
#[derive(Clone)]
pub struct ItemKinds {
    inner: Arc<RwLock<BTreeMap<&'static str, KindSpec>>>,
}

impl std::fmt::Debug for ItemKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.ids()).finish()
    }
}

impl Default for ItemKinds {
    fn default() -> Self {
        Self::new()
    }
}

impl ItemKinds {
    /// The registry with the built-in kinds.
    #[must_use]
    pub fn new() -> Self {
        let kinds = Self {
            inner: Arc::new(RwLock::new(BTreeMap::new())),
        };
        for spec in BUILTIN {
            kinds.register(*spec);
        }
        kinds
    }

    /// Registers `spec`. A kind that is already registered keeps its first registration (two
    /// plugins never fight over a kind), and a malformed id is ignored; both answer `false`.
    pub fn register(&self, spec: KindSpec) -> bool {
        if !valid_kind(spec.id) {
            return false;
        }
        let mut map = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(spec.id) {
            return false;
        }
        map.insert(spec.id, spec);
        true
    }

    /// The kind `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<KindSpec> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied()
    }

    /// Every registered kind, sorted by id.
    #[must_use]
    pub fn all(&self) -> Vec<KindSpec> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .copied()
            .collect()
    }

    /// The registered ids, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{BUILTIN, ItemKinds, KindSpec, valid_kind};

    #[test]
    fn kind_ids_are_dotted_lower_case_words() {
        for good in ["container", "k8s.workload", "cloud.server", "a1.b_2"] {
            assert!(valid_kind(good), "{good}");
        }
        for bad in ["", "Container", "k8s..x", ".x", "x.", "1x", "a-b", "a b"] {
            assert!(!valid_kind(bad), "{bad}");
        }
        assert!(!valid_kind(&"a".repeat(65)));
    }

    #[test]
    fn the_builtin_kinds_are_well_formed_and_unique() {
        let kinds = ItemKinds::new();
        assert_eq!(kinds.all().len(), BUILTIN.len(), "no id is listed twice");
        for spec in BUILTIN {
            assert!(valid_kind(spec.id));
            assert!(!spec.title.is_empty() && !spec.plural.is_empty());
            assert!(
                spec.adoptable || spec.verbs.is_empty(),
                "{}: verbs need adoption",
                spec.id
            );
        }
    }

    #[test]
    fn a_plugin_adds_a_kind_once_and_cannot_replace_one() {
        let kinds = ItemKinds::new();
        let spec = KindSpec {
            id: "k8s.workload",
            title: "Workload",
            plural: "Workloads",
            description: "A Deployment, StatefulSet or DaemonSet.",
            adoptable: true,
            verbs: &[],
            summary: &["namespace"],
        };
        assert!(kinds.register(spec));
        assert!(!kinds.register(KindSpec {
            title: "Other",
            ..spec
        }));
        assert_eq!(kinds.get("k8s.workload").unwrap().title, "Workload");
        assert!(!kinds.register(KindSpec {
            id: "Bad Id",
            ..spec
        }));
        // A clone is the same registry.
        assert!(kinds.clone().get("k8s.workload").is_some());
    }
}
