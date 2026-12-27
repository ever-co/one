//! What the node keeps on disk about its workloads, and what it never keeps (spec 025 / H04
//! decision 12).
//!
//! - **The last desired state** (`desired.json` in the state directory, 0600): what the node
//!   reconciles against while One is unreachable. It holds **references** to secrets, never their
//!   values: [`DesiredStore::save`] refuses a document in which a secret object carries a value.
//! - **Secret values** are fetched just in time and held in memory; one that must be a file is
//!   written only under a tmpfs mount ([`write_secret_file`]), never to the node's disk.
//! - [`scan`] looks for planted values in a tree (A-H04-9's check after a deploy), skipping tmpfs
//!   mounts.
//!
//! The content of the desired state is spec H05's; this module only stores it.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Where secret files go: a tmpfs on systemd hosts.
pub const SECRETS_DIR: &str = "/run/ever-one/secrets";

/// Why a desired state was not kept.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesiredError {
    /// A secret object carries a value (at this JSON pointer).
    #[error("a secret value at {0}: the desired state holds references only")]
    SecretValue(String),
    /// The file could not be written.
    #[error("the desired state could not be written: {0}")]
    Io(String),
}

/// A secret is an object with a `secret` key (its name); it may carry `ref`, `version` and
/// `mount`, never `value`, `data` or `plaintext`.
fn secret_value(value: &Value, at: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if map.contains_key("secret")
                && ["value", "data", "plaintext"]
                    .iter()
                    .any(|k| map.contains_key(*k))
            {
                return Some(if at.is_empty() {
                    "/".into()
                } else {
                    at.to_owned()
                });
            }
            map.iter().find_map(|(k, v)| {
                secret_value(
                    v,
                    &format!("{at}/{}", k.replace('~', "~0").replace('/', "~1")),
                )
            })
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, v)| secret_value(v, &format!("{at}/{i}"))),
        _ => None,
    }
}

/// The node's last desired state.
#[derive(Debug, Clone)]
pub struct DesiredStore {
    path: Option<PathBuf>,
}

impl DesiredStore {
    /// The store under `state_dir` (none: nothing is kept).
    #[must_use]
    pub fn at(state_dir: Option<&Path>) -> Self {
        Self {
            path: state_dir.map(|d| d.join("desired.json")),
        }
    }

    /// Keeps `desired`, replacing the last one atomically.
    ///
    /// # Errors
    /// [`DesiredError::SecretValue`] for a document with a secret value in it (nothing is
    /// written); [`DesiredError::Io`].
    pub fn save(&self, desired: &Value) -> Result<(), DesiredError> {
        if let Some(at) = secret_value(desired, "") {
            return Err(DesiredError::SecretValue(at));
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        let io = |e: std::io::Error| DesiredError::Io(e.to_string());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(desired).unwrap_or_default()).map_err(io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(io)?;
        }
        std::fs::rename(&tmp, path).map_err(io)
    }

    /// The last desired state, when one was kept.
    #[must_use]
    pub fn load(&self) -> Option<Value> {
        let text = std::fs::read(self.path.as_ref()?).ok()?;
        serde_json::from_slice(&text).ok()
    }
}

/// The tmpfs mount points of `/proc/mounts` (text).
#[must_use]
pub fn tmpfs_mounts(mounts: &str) -> Vec<PathBuf> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (_, mount, fs) = (parts.next()?, parts.next()?, parts.next()?);
            (fs == "tmpfs" || fs == "ramfs").then(|| PathBuf::from(mount.replace("\\040", " ")))
        })
        .collect()
}

/// Writes a secret file under `dir`, which must be on a tmpfs listed in `mounts`.
///
/// # Errors
/// When `dir` is not on a tmpfs (nothing is written), or the write fails.
pub fn write_secret_file(
    dir: &Path,
    mounts: &str,
    name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return Err("a secret file's name is one plain file name".into());
    }
    let on_tmpfs = tmpfs_mounts(mounts).iter().any(|m| dir.starts_with(m));
    if !on_tmpfs {
        return Err(format!(
            "{} is not on a tmpfs: secret files never go to the node's disk",
            dir.display()
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(name);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))
            .map_err(|e| e.to_string())?;
    }
    Ok(path)
}

/// The files under `root` that contain any of `needles`, skipping the directories in `skip`
/// (the tmpfs mounts). Files over 64 MiB are skipped; symbolic links are not followed.
#[must_use]
pub fn scan(root: &Path, needles: &[&[u8]], skip: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if skip.iter().any(|s| dir.starts_with(s)) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && entry.metadata().is_ok_and(|m| m.len() <= 64 << 20)
                && let Ok(bytes) = std::fs::read(&path)
                && needles
                    .iter()
                    .any(|n| !n.is_empty() && bytes.windows(n.len()).any(|w| w == *n))
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{DesiredError, DesiredStore, scan, tmpfs_mounts, write_secret_file};

    fn tempdir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ever-one-{name}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_desired_state_keeps_references_and_refuses_values() {
        let dir = tempdir("desired");
        let store = DesiredStore::at(Some(&dir));
        let good = json!({ "processes": [{ "name": "web",
            "env": { "DATABASE_URL": { "secret": "db-url", "ref": "sec_1", "version": 3 } } }] });
        store.save(&good).unwrap();
        assert_eq!(store.load(), Some(good));
        let bad = json!({ "processes": [{ "name": "web",
            "env": { "DATABASE_URL": { "secret": "db-url", "value": "postgres://u:planted@db" } } }] });
        assert_eq!(
            store.save(&bad),
            Err(DesiredError::SecretValue(
                "/processes/0/env/DATABASE_URL".into()
            ))
        );
        // Nothing of the refused document reached the disk.
        let text = std::fs::read_to_string(dir.join("desired.json")).unwrap();
        assert!(!text.contains("planted"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_scan_finds_a_planted_value_and_skips_tmpfs() {
        // A-H04-9's instrument: a deliberately written file proves the scan works.
        let root = tempdir("scan");
        std::fs::create_dir_all(root.join("var/lib/app")).unwrap();
        std::fs::write(root.join("var/lib/app/config"), b"name=web\n").unwrap();
        let needle: &[u8] = b"planted-secret-7f3a";
        assert!(scan(&root, &[needle], &[]).is_empty(), "a clean tree");
        std::fs::write(
            root.join("var/lib/app/leak.env"),
            b"TOKEN=planted-secret-7f3a\n",
        )
        .unwrap();
        assert_eq!(
            scan(&root, &[needle], &[]),
            vec![root.join("var/lib/app/leak.env")]
        );
        // What lives on a tmpfs is not the node's disk.
        std::fs::create_dir_all(root.join("run/ever-one/secrets")).unwrap();
        std::fs::write(root.join("run/ever-one/secrets/token"), needle).unwrap();
        let found = scan(&root, &[needle], &[root.join("run")]);
        assert_eq!(found, vec![root.join("var/lib/app/leak.env")]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn secret_files_go_to_a_tmpfs_only() {
        let dir = tempdir("secrets");
        let mounts = format!(
            "tmpfs {} tmpfs rw 0 0\n/dev/vda1 / ext4 rw 0 0\n",
            dir.display()
        );
        let written = write_secret_file(&dir.join("s"), &mounts, "token", b"v").unwrap();
        assert!(written.exists());
        let disk = tempdir("not-tmpfs");
        assert!(write_secret_file(&disk, "/dev/vda1 / ext4 rw 0 0\n", "token", b"v").is_err());
        assert!(!disk.join("token").exists(), "nothing written off tmpfs");
        assert!(write_secret_file(&dir, &mounts, "../x", b"v").is_err());
        assert_eq!(
            tmpfs_mounts("tmpfs /run tmpfs rw 0 0\nproc /proc proc rw 0 0\n").len(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&disk).unwrap();
    }
}
