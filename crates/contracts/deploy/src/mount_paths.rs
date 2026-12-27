//! The path rules of mounts and volumes (spec 034 / H13 decisions 1 and 12).
//!
//! A path is checked in its normal form: `//` and `/./` collapse, a trailing `/` goes, and a `..`
//! component is refused outright (it is never resolved, so no spelling climbs out of a base). The
//! node checks the same rules again on the resolved path, so a symbolic link cannot reach a denied
//! place either.

/// Paths inside a process nothing is mounted over: the root and the kernel's filesystems. A mount
/// under `/proc` or `/sys` is refused too; one under `/dev` (a tmpfs at `/dev/shm`) is not.
pub const MOUNT_DENY: [&str; 4] = ["/", "/proc", "/sys", "/dev"];

/// Host paths a bind volume never names, nor anything under them (decision 12): the root, the
/// system's configuration, the kernel's filesystems, boot files, runtime state with the engine
/// sockets, the engines' data roots and the agent's own state. The node adds its engine's actual
/// data root and socket when they live elsewhere.
pub const BIND_DENY: [&str; 11] = [
    "/",
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/run",
    "/var/run",
    "/var/lib/docker",
    "/var/lib/containers",
    "/var/lib/ever-one",
];

/// The longest path accepted (Linux's `PATH_MAX`).
pub const PATH_MAX: usize = 4096;

/// Why a path is not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// It does not start with `/` (an absolute path was asked for).
    NotAbsolute,
    /// It starts with `/` (a relative path was asked for).
    NotRelative,
    /// It is empty, or nothing is left of it once `.` components go.
    Empty,
    /// It has a `..` component.
    ParentStep,
    /// It holds a NUL byte.
    Nul,
    /// It is longer than [`PATH_MAX`].
    TooLong,
}

impl PathError {
    /// What a person reads.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NotAbsolute => "is not an absolute path",
            Self::NotRelative => "is not a relative path",
            Self::Empty => "is empty",
            Self::ParentStep => "has a `..` step",
            Self::Nul => "holds a NUL byte",
            Self::TooLong => "is longer than 4096 bytes",
        }
    }
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for PathError {}

/// The components of `path` that count: no empty ones and no `.`.
fn components(path: &str) -> Result<Vec<&str>, PathError> {
    if path.len() > PATH_MAX {
        return Err(PathError::TooLong);
    }
    if path.contains('\0') {
        return Err(PathError::Nul);
    }
    let parts: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if parts.contains(&"..") {
        return Err(PathError::ParentStep);
    }
    Ok(parts)
}

/// The normal form of an absolute path (`/` for the root).
///
/// # Errors
/// The [`PathError`] that makes it unacceptable.
pub fn normalize_absolute(path: &str) -> Result<String, PathError> {
    if !path.starts_with('/') {
        return Err(PathError::NotAbsolute);
    }
    let parts = components(path)?;
    Ok(format!("/{}", parts.join("/")))
}

/// The normal form of a relative path, which stays below its base.
///
/// # Errors
/// The [`PathError`] that makes it unacceptable.
pub fn normalize_relative(path: &str) -> Result<String, PathError> {
    if path.starts_with('/') {
        return Err(PathError::NotRelative);
    }
    let parts = components(path)?;
    if parts.is_empty() {
        return Err(PathError::Empty);
    }
    Ok(parts.join("/"))
}

/// Whether the normal path `path` is `base` or below it.
#[must_use]
pub fn is_within(path: &str, base: &str) -> bool {
    if base == "/" {
        return true;
    }
    path == base
        || path
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Why `path` cannot be a mount path inside a process, or `None` when it can.
#[must_use]
pub fn mount_path_problem(path: &str) -> Option<String> {
    let normal = match normalize_absolute(path) {
        Ok(n) => n,
        Err(e) => return Some(format!("the mount path `{path}` {e}")),
    };
    let denied = MOUNT_DENY.contains(&normal.as_str())
        || is_within(&normal, "/proc")
        || is_within(&normal, "/sys");
    denied.then(|| format!("nothing is mounted over `{normal}`"))
}

/// Why `path` cannot be a bind volume's host path, or `None` when it can. `extra` adds the node's
/// own denied places (its engine's data root and socket) to [`BIND_DENY`].
#[must_use]
pub fn bind_path_problem(path: &str, extra: &[&str]) -> Option<String> {
    let normal = match normalize_absolute(path) {
        Ok(n) => n,
        Err(e) => return Some(format!("the host path `{path}` {e}")),
    };
    BIND_DENY
        .iter()
        .chain(extra)
        .find(|deny| {
            if **deny == "/" {
                normal == "/"
            } else {
                is_within(&normal, deny)
            }
        })
        .map(|deny| {
            if *deny == normal {
                format!("the host path `{normal}` may not be bind-mounted")
            } else {
                format!("the host path `{normal}` is under `{deny}`, which may not be bind-mounted")
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_paths_take_their_normal_form() {
        assert_eq!(normalize_absolute("/").unwrap(), "/");
        assert_eq!(
            normalize_absolute("//var//lib/./app/").unwrap(),
            "/var/lib/app"
        );
        assert_eq!(normalize_absolute("/data").unwrap(), "/data");
        assert_eq!(normalize_absolute("data"), Err(PathError::NotAbsolute));
        assert_eq!(normalize_absolute(""), Err(PathError::NotAbsolute));
        assert_eq!(normalize_absolute("/a/../etc"), Err(PathError::ParentStep));
        assert_eq!(normalize_absolute("/a/b\0"), Err(PathError::Nul));
        let long = format!("/{}", "a".repeat(PATH_MAX));
        assert_eq!(normalize_absolute(&long), Err(PathError::TooLong));
        // A name that only starts with dots is a name.
        assert_eq!(normalize_absolute("/a/..b/.c").unwrap(), "/a/..b/.c");
    }

    #[test]
    fn relative_paths_stay_below_their_base() {
        assert_eq!(
            normalize_relative("conf.d//site.conf").unwrap(),
            "conf.d/site.conf"
        );
        assert_eq!(normalize_relative("./a/./b/").unwrap(), "a/b");
        assert_eq!(normalize_relative("/etc/x"), Err(PathError::NotRelative));
        assert_eq!(normalize_relative("."), Err(PathError::Empty));
        assert_eq!(normalize_relative(""), Err(PathError::Empty));
        assert_eq!(normalize_relative("a/../../b"), Err(PathError::ParentStep));
        assert_eq!(normalize_relative(".."), Err(PathError::ParentStep));
    }

    #[test]
    fn within_compares_whole_components() {
        assert!(is_within("/etc", "/etc") && is_within("/etc/nginx", "/etc"));
        assert!(!is_within("/etcetera", "/etc"));
        assert!(is_within("/anything", "/"));
    }

    #[test]
    fn mounts_never_cover_the_root_or_the_kernel_filesystems() {
        for denied in [
            "/",
            "/proc",
            "/sys",
            "/dev",
            "/proc/1",
            "/sys/fs/cgroup",
            "//proc/",
        ] {
            assert!(mount_path_problem(denied).is_some(), "{denied}");
        }
        assert!(mount_path_problem("relative").is_some());
        assert!(mount_path_problem("/a/../proc").is_some());
        // Control: ordinary places, and a tmpfs under /dev.
        for allowed in ["/data", "/var/lib/app", "/dev/shm", "/procfs", "/system"] {
            assert_eq!(mount_path_problem(allowed), None, "{allowed}");
        }
    }

    #[test]
    fn every_denied_host_path_is_refused_with_what_is_below_it() {
        for deny in BIND_DENY {
            let problem = bind_path_problem(deny, &[]).expect(deny);
            assert!(problem.contains("may not be bind-mounted"), "{problem}");
            if deny != "/" {
                let below = format!("{deny}/x");
                assert!(bind_path_problem(&below, &[]).is_some(), "{below}");
                // Other spellings of the same place are the same place.
                let spelled = format!("/.{deny}//");
                assert!(bind_path_problem(&spelled, &[]).is_some(), "{spelled}");
            }
        }
        assert!(bind_path_problem("/srv/../etc", &[]).is_some());
        assert!(bind_path_problem("srv/data", &[]).is_some());
        assert!(
            bind_path_problem("/srv/data", &["/srv"]).is_some(),
            "the node's own list"
        );
        // Control: a place outside every list.
        for allowed in [
            "/srv/data",
            "/home/app/uploads",
            "/var/lib/app",
            "/mnt/disk1",
            "/etcetera",
        ] {
            assert_eq!(bind_path_problem(allowed, &[]), None, "{allowed}");
        }
    }

    /// A small deterministic generator, so the property runs the same way everywhere.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            let n = u64::try_from(of.len()).unwrap();
            of[usize::try_from(self.next() % n).unwrap()]
        }
    }

    #[test]
    fn normalising_is_stable_and_never_climbs_out() {
        let parts = [
            "", ".", "..", "a", "etc", "proc", "..b", ".c", "x y", "dev", "shm",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..20_000 {
            let len = usize::try_from(rng.next() % 7).unwrap();
            let body: Vec<&str> = (0..len).map(|_| rng.pick(&parts)).collect();
            let relative = body.join("/");
            let absolute = format!("/{relative}");
            match normalize_absolute(&absolute) {
                Ok(normal) => {
                    assert!(normal.starts_with('/'), "{absolute} -> {normal}");
                    assert!(
                        !normal.split('/').any(|c| c == ".." || c == "."),
                        "{normal}"
                    );
                    assert!(!normal.contains("//"), "{normal}");
                    assert_eq!(normalize_absolute(&normal).unwrap(), normal, "stable");
                    // A rule holds for every spelling: the problem follows the normal form.
                    assert_eq!(
                        bind_path_problem(&absolute, &[]).is_some(),
                        bind_path_problem(&normal, &[]).is_some(),
                        "{absolute}"
                    );
                }
                Err(e) => assert_eq!(e, PathError::ParentStep, "{absolute}"),
            }
            match normalize_relative(&relative) {
                Ok(normal) => {
                    assert!(!normal.starts_with('/') && !normal.is_empty(), "{normal}");
                    assert!(
                        !normal.split('/').any(|c| c == ".." || c == "."),
                        "{normal}"
                    );
                    assert_eq!(normalize_relative(&normal).unwrap(), normal, "stable");
                }
                Err(e) => assert!(
                    matches!(
                        e,
                        PathError::ParentStep | PathError::Empty | PathError::NotRelative
                    ),
                    "{relative}: {e:?}"
                ),
            }
        }
    }
}
