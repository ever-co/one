//! File variables (spec 030 / H09 decision 17): content mounted into a process at an absolute
//! path. Plain content is sealed in the row like a plain value (at most 1 MiB); secret content
//! lives in the backend like a secret (at most 64 KiB, the backends' value limit) and is mounted
//! from tmpfs by the agent. `render: true` expands `${{ }}` inside plain content, and secrecy
//! propagates: a plain file that renders a secret is delivered as a secret file.

use ever_one_core::OneError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// The most plain content one file holds.
pub(crate) const MAX_PLAIN_FILE_BYTES: usize = 1024 * 1024;
/// The most content one resource's files hold together.
pub(crate) const MAX_FILES_BYTES: usize = 16 * 1024 * 1024;
/// A file's default mode (read-only for everyone).
pub(crate) const DEFAULT_MODE: u32 = 0o444;

/// A file variable's mount (the `file` column).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileSpec {
    /// Where the file is mounted: absolute, normalised, not under `/proc`, `/sys` or `/dev`.
    pub(crate) mount_path: String,
    /// The mode: a number (`292`) or octal text (`"0444"`, the default); at most `0o7777`.
    #[serde(default = "default_mode", deserialize_with = "mode")]
    pub(crate) mode: u32,
    /// Owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) uid: Option<u32>,
    /// Group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gid: Option<u32>,
    /// Expand `${{ }}` inside the content (plain files only).
    #[serde(default)]
    pub(crate) render: bool,
    /// Keep the content as a secret (tmpfs on the node).
    #[serde(default)]
    pub(crate) secret: bool,
}

const fn default_mode() -> u32 {
    DEFAULT_MODE
}

/// A mode as a number, or as octal text the way people write it (`"0444"`, `"640"`).
fn mode<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    use serde::de::Error as _;
    match Value::deserialize(deserializer)? {
        Value::Number(n) => n
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| D::Error::custom("`mode` is a small non-negative number")),
        Value::String(text) => {
            let digits = text.strip_prefix("0o").unwrap_or(&text);
            if digits.is_empty() || digits.len() > 5 {
                return Err(D::Error::custom("`mode` is octal text such as \"0444\""));
            }
            u32::from_str_radix(digits, 8)
                .map_err(|_| D::Error::custom("`mode` is octal text such as \"0444\""))
        }
        _ => Err(D::Error::custom(
            "`mode` is a number or octal text such as \"0444\"",
        )),
    }
}

impl FileSpec {
    /// Parses and checks a mount (decision 17).
    ///
    /// # Errors
    /// [`OneError::Invalid`] naming the problem.
    pub(crate) fn parse(value: &Value) -> Result<Self, OneError> {
        let spec: Self = serde_json::from_value(value.clone())
            .map_err(|e| OneError::invalid(format!("invalid-file: {e}")))?;
        spec.check()
            .map_err(|why| OneError::invalid(format!("invalid-file: {why}")))?;
        Ok(spec)
    }

    fn check(&self) -> Result<(), String> {
        let p = &self.mount_path;
        if !p.starts_with('/') || p.len() > 4096 || p.ends_with('/') {
            return Err("`mount_path` is an absolute file path".into());
        }
        if p.split('/')
            .skip(1)
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        {
            return Err("`mount_path` has no empty, `.` or `..` segment".into());
        }
        if p.chars().any(char::is_control) {
            return Err("`mount_path` has no control characters".into());
        }
        for reserved in ["/proc", "/sys", "/dev"] {
            if p == reserved || p.starts_with(&format!("{reserved}/")) {
                return Err(format!("a file cannot be mounted under `{reserved}`"));
            }
        }
        if self.mode > 0o7777 {
            return Err("`mode` is at most 0o7777".into());
        }
        if self.secret && self.render {
            return Err(
                "a secret file is not rendered: reference the secrets from a plain file with \
                 `render: true`, which makes that file secret"
                    .into(),
            );
        }
        Ok(())
    }

    /// The most content this file may hold.
    pub(crate) const fn max_bytes(&self) -> usize {
        if self.secret {
            ever_one_secrets_api::MAX_VALUE_BYTES
        } else {
            MAX_PLAIN_FILE_BYTES
        }
    }

    /// Whether a stored mount keeps its content as a secret.
    pub(crate) fn is_secret(stored: &Value) -> bool {
        stored.get("secret").and_then(Value::as_bool) == Some(true)
    }

    /// Whether a stored mount renders its content.
    pub(crate) fn renders(stored: &Value) -> bool {
        stored.get("render").and_then(Value::as_bool) == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{DEFAULT_MODE, FileSpec, MAX_PLAIN_FILE_BYTES};

    /// Decision 17's validation: an absolute, normalised path outside the kernel's trees.
    #[test]
    fn mounts_are_absolute_and_stay_out_of_the_kernels_trees() {
        let ok = FileSpec::parse(&json!({ "mount_path": "/etc/nginx/conf.d/app.conf" })).unwrap();
        assert_eq!(ok.mode, DEFAULT_MODE);
        assert!(!ok.secret && !ok.render);
        assert_eq!(ok.max_bytes(), MAX_PLAIN_FILE_BYTES);
        for bad in [
            json!({ "mount_path": "etc/app.conf" }),
            json!({ "mount_path": "/etc/" }),
            json!({ "mount_path": "/" }),
            json!({ "mount_path": "/etc/../proc/x" }),
            json!({ "mount_path": "/etc/./x" }),
            json!({ "mount_path": "/etc//x" }),
            json!({ "mount_path": "/etc/x\n" }),
            json!({ "mount_path": "/proc/self/environ" }),
            json!({ "mount_path": "/sys/x" }),
            json!({ "mount_path": "/dev" }),
            json!({ "mount_path": format!("/{}", "a".repeat(4096)) }),
            json!({ "mount_path": "/etc/x", "owner": 1 }),
            json!({}),
        ] {
            assert!(FileSpec::parse(&bad).is_err(), "{bad}");
        }
        // A known-good control next to each refusal: these look alike and are fine.
        for good in [
            json!({ "mount_path": "/devices/x" }),
            json!({ "mount_path": "/process/x" }),
            json!({ "mount_path": "/etc/x..y/.hidden" }),
        ] {
            assert!(FileSpec::parse(&good).is_ok(), "{good}");
        }
    }

    /// Modes are numbers or octal text; owners are plain ids.
    #[test]
    fn modes_read_as_people_write_them() {
        let mode = |m: serde_json::Value| {
            FileSpec::parse(&json!({ "mount_path": "/etc/x", "mode": m })).map(|s| s.mode)
        };
        assert_eq!(mode(json!("0444")).unwrap(), 0o444);
        assert_eq!(mode(json!("640")).unwrap(), 0o640);
        assert_eq!(mode(json!("0o600")).unwrap(), 0o600);
        assert_eq!(mode(json!(292)).unwrap(), 0o444);
        assert_eq!(mode(json!("7777")).unwrap(), 0o7777);
        for bad in [
            json!("0888"),
            json!("17777"),
            json!(0o10000),
            json!(-1),
            json!(""),
            json!("rw-r--r--"),
            json!(true),
        ] {
            assert!(mode(bad.clone()).is_err(), "{bad}");
        }
        let owned =
            FileSpec::parse(&json!({ "mount_path": "/run/app/key", "uid": 1000, "gid": 1000 }))
                .unwrap();
        assert_eq!((owned.uid, owned.gid), (Some(1000), Some(1000)));
    }

    /// A secret file holds at most a secret's size and is never rendered; a stored mount says
    /// what it is without being parsed again.
    #[test]
    fn secret_files_are_small_and_never_rendered() {
        let stored = json!({ "mount_path": "/run/creds.json", "secret": true, "mode": "0400" });
        let secret = FileSpec::parse(&stored).unwrap();
        assert_eq!(secret.max_bytes(), 64 * 1024);
        assert!(FileSpec::is_secret(&stored) && !FileSpec::renders(&stored));
        assert!(
            FileSpec::parse(&json!({ "mount_path": "/run/x", "secret": true, "render": true }))
                .is_err()
        );
        let rendered = json!({ "mount_path": "/etc/app.conf", "render": true });
        assert!(FileSpec::parse(&rendered).is_ok(), "the control");
        assert!(FileSpec::renders(&rendered) && !FileSpec::is_secret(&rendered));
        // What is stored is what was parsed, mode as a number.
        let again = serde_json::to_value(&secret).unwrap();
        assert_eq!(again["mode"], 0o400);
        assert_eq!(FileSpec::parse(&again).unwrap(), secret);
    }
}
