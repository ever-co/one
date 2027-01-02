//! Where the agent itself runs: on the host, or in a container that it must never act on.
//!
//! These read the agent's **own** filesystem (`/`), not the host root it was given: a container
//! engine leaves `/.dockerenv` (Docker) or `/run/.containerenv` (Podman) in every container, and
//! the container's id shows in the process's mount table and control groups.

use std::collections::BTreeSet;
use std::path::Path;

/// The most bytes read of one of the process's own files.
const MAX_READ: u64 = 256 * 1024;

/// Text that comes right before a container's id in the mount table or the control-group file.
const ID_MARKERS: &[&str] = &[
    "containers/",
    "docker/",
    "docker-",
    "libpod-",
    "crio-",
    "cri-containerd-",
];

/// Whether the filesystem whose root is `fs_root` is a container's.
#[must_use]
pub fn in_a_container(fs_root: &Path) -> bool {
    fs_root.join(".dockerenv").exists() || fs_root.join("run/.containerenv").exists()
}

/// The ids (or id prefixes) of the container this agent runs in; empty when it runs on the host.
#[must_use]
pub fn own_container_ids() -> Vec<String> {
    ids_at(Path::new("/"))
}

/// [`own_container_ids`] of the filesystem whose root is `fs_root`: 64-hex ids from
/// `proc/self/mountinfo` and `proc/self/cgroup`, and the host name when it is a short id (the
/// engines' default).
pub(crate) fn ids_at(fs_root: &Path) -> Vec<String> {
    if !in_a_container(fs_root) {
        return Vec::new();
    }
    let mut ids = BTreeSet::new();
    for file in ["proc/self/mountinfo", "proc/self/cgroup"] {
        if let Some(text) = read(&fs_root.join(file)) {
            ids.extend(ids_in(&text));
        }
    }
    if let Some(name) = read(&fs_root.join("etc/hostname")) {
        let name = name.trim();
        if (12..=64).contains(&name.len()) && hex(name) {
            ids.insert(name.to_owned());
        }
    }
    ids.into_iter().collect()
}

/// Whether the container `id` (full) is one of `own` (ids or id prefixes).
#[must_use]
pub fn is_own(id: &str, own: &[String]) -> bool {
    !id.is_empty() && own.iter().any(|mine| id.starts_with(mine.as_str()))
}

/// Whether `id` is a container's full id: 64 lower-case hexadecimal digits.
#[must_use]
pub fn full_id(id: &str) -> bool {
    id.len() == 64 && hex(id)
}

fn hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Every 64-hex id that follows one of [`ID_MARKERS`] in `text`.
pub(crate) fn ids_in(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for marker in ID_MARKERS {
        let mut rest = text;
        while let Some(at) = rest.find(marker) {
            let after = &rest[at + marker.len()..];
            if let Some(id) = after.get(..64)
                && full_id(id)
                && !after.as_bytes().get(64).is_some_and(u8::is_ascii_hexdigit)
            {
                found.push(id.to_owned());
            }
            rest = after;
        }
    }
    found
}

fn read(path: &Path) -> Option<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_READ).read_to_string(&mut text).ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::{full_id, ids_at, ids_in, in_a_container, is_own};

    const ID: &str = "4f1c2e9b8a7d6c5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e";

    fn root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ever-one-adopted-own-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("proc/self")).unwrap();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        root
    }

    #[test]
    fn ids_are_found_after_the_engines_markers_only() {
        let mountinfo = format!(
            "1 2 0:1 / / rw - overlay overlay rw,lowerdir=/var/lib/docker/overlay2/{ID}/diff\n\
             3 4 8:1 /var/lib/docker/containers/{ID}/hostname /etc/hostname rw - ext4 /dev/sda1 rw\n"
        );
        assert_eq!(ids_in(&mountinfo), vec![ID.to_owned()]);
        assert_eq!(
            ids_in(&format!("0::/system.slice/docker-{ID}.scope\n")),
            vec![ID.to_owned()]
        );
        assert_eq!(
            ids_in(&format!("0::/machine.slice/libpod-{ID}.scope/container")),
            vec![ID.to_owned()]
        );
        // Too short, too long, or upper case: not an id.
        assert_eq!(
            ids_in(&format!("docker/{}", &ID[..63])),
            Vec::<String>::new()
        );
        assert_eq!(ids_in(&format!("docker/{ID}a")), Vec::<String>::new());
        assert_eq!(
            ids_in(&format!("docker/{}", ID.to_uppercase())),
            Vec::<String>::new()
        );
        assert!(full_id(ID) && !full_id(&ID[..12]));
    }

    #[test]
    fn an_agent_in_a_container_knows_its_own_id_and_one_on_the_host_has_none() {
        let host = root("host");
        std::fs::write(
            host.join("proc/self/cgroup"),
            format!("0::/system.slice/docker-{ID}.scope\n"),
        )
        .unwrap();
        assert!(!in_a_container(&host));
        assert!(
            ids_at(&host).is_empty(),
            "without the engine's marker file it is the host"
        );
        let boxed = root("boxed");
        std::fs::write(boxed.join(".dockerenv"), "").unwrap();
        std::fs::write(
            boxed.join("proc/self/cgroup"),
            format!("0::/system.slice/docker-{ID}.scope\n"),
        )
        .unwrap();
        std::fs::write(boxed.join("etc/hostname"), format!("{}\n", &ID[..12])).unwrap();
        assert!(in_a_container(&boxed));
        let ids = ids_at(&boxed);
        assert_eq!(ids, vec![ID[..12].to_owned(), ID.to_owned()]);
        assert!(is_own(ID, &ids));
        assert!(!is_own(&"0".repeat(64), &ids), "control: another container");
        // A host name that is not an id is not taken for one.
        std::fs::write(boxed.join("etc/hostname"), "agent\n").unwrap();
        assert_eq!(ids_at(&boxed), vec![ID.to_owned()]);
        std::fs::remove_dir_all(&host).unwrap();
        std::fs::remove_dir_all(&boxed).unwrap();
    }
}
