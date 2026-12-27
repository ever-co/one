//! Typed runtime options of a process and its GPU request (spec 026 / H05 decisions 10a, 11a): what
//! a process may ask of the container it runs in, field by field. There is no free-form engine-flag
//! passthrough.
//!
//! Every option is optional and skipped when absent, so a workload that uses none serialises,
//! and hashes, exactly as before (H01 decision 29).
//!
//! **Privilege.** A process is *privileged* when it asks for a privileged container, for host
//! devices, or for a capability outside [`CAP_ALLOW_LIST`]. Platform targets refuse it at
//! placement (their `privileged_allowed` capability is false); a workspace's own nodes allow it,
//! with an audit row ([`RuntimeOptions::needs_privilege`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The capabilities a process may add on any target: the engine's own default set, which every
/// container drops (decision 11) and a process takes back by name.
pub const CAP_ALLOW_LIST: [&str; 14] = [
    "AUDIT_WRITE",
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "MKNOD",
    "NET_BIND_SERVICE",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_CHROOT",
];

/// The kernel parameters a container has its own copy of (decision 11a: namespaced keys only).
pub const SYSCTL_PREFIXES: [&str; 6] = [
    "net.",
    "kernel.shm",
    "kernel.msg",
    "kernel.sem",
    "fs.mqueue.",
    "kernel.domainname",
];

/// The resource limits a process may set (`ulimit` names).
pub const ULIMITS: [&str; 10] = [
    "core", "cpu", "fsize", "locks", "memlock", "msgqueue", "nice", "nofile", "nproc", "stack",
];

/// The GPUs a process asks for (decision 10a): all of the node's, or a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum GpuRequest {
    /// This many GPUs.
    Count(u32),
    /// Every GPU of the node (`"all"`).
    All(AllGpus),
}

/// The word `all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AllGpus {
    /// Every GPU.
    All,
}

/// A tmpfs mounted into the container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TmpfsMount {
    /// Where (an absolute path).
    pub path: String,
    /// Its size in MiB.
    pub size_mib: u32,
}

/// One `ulimit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Ulimit {
    /// The soft limit.
    pub soft: i64,
    /// The hard limit.
    pub hard: i64,
}

/// What a process asks of its container beyond its image, command and size.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RuntimeOptions {
    /// Capabilities to add back (by name, without `CAP_`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
    /// Namespaced kernel parameters.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sysctls: BTreeMap<String, String>,
    /// Host devices (`/dev/x` or `/dev/x:/dev/y[:rwm]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
    /// The size of `/dev/shm`, in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shm_mib: Option<u32>,
    /// tmpfs mounts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmpfs: Vec<TmpfsMount>,
    /// Run a tiny init as PID 1 (reaps zombies, forwards signals).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init: Option<bool>,
    /// The signal that stops the process (`SIGTERM` unless set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    /// The container's host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// Extra `/etc/hosts` entries (`name:address`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hosts: Vec<String>,
    /// `ulimit`s by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ulimits: BTreeMap<String, Ulimit>,
    /// A read-only root filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_root: Option<bool>,
    /// A privileged container (only where the target allows it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
}

fn valid_signal(s: &str) -> bool {
    s.strip_prefix("SIG").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '+')
    })
}

fn valid_hostname(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && !s.starts_with('-')
}

impl RuntimeOptions {
    /// Whether the options need a target that allows privilege: a privileged container, host
    /// devices, or a capability outside [`CAP_ALLOW_LIST`].
    #[must_use]
    pub fn needs_privilege(&self) -> bool {
        self.privileged
            || !self.devices.is_empty()
            || self
                .cap_add
                .iter()
                .any(|c| !CAP_ALLOW_LIST.contains(&c.as_str()))
    }

    /// What is wrong with the options, as (pointer below the options, message).
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (i, cap) in self.cap_add.iter().enumerate() {
            if cap.is_empty() || !cap.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                out.push((
                    format!("/cap_add/{i}"),
                    format!(
                        "`{cap}` is not a capability name (`NET_BIND_SERVICE`, without `CAP_`)"
                    ),
                ));
            }
        }
        for key in self.sysctls.keys() {
            if !SYSCTL_PREFIXES.iter().any(|p| key.starts_with(p)) {
                out.push((
                    format!("/sysctls/{key}"),
                    format!("`{key}` is not a namespaced kernel parameter (`net.*`, `kernel.shm*`, `kernel.msg*`, `kernel.sem`, `fs.mqueue.*`)"),
                ));
            }
        }
        for (i, device) in self.devices.iter().enumerate() {
            let mut parts = device.split(':');
            let host = parts.next().unwrap_or_default();
            let inside = parts.next();
            let perms = parts.next();
            let ok = host.starts_with("/dev/")
                && inside.is_none_or(|p| p.starts_with("/dev/"))
                && perms.is_none_or(|p| !p.is_empty() && p.chars().all(|c| "rwm".contains(c)))
                && parts.next().is_none();
            if !ok {
                out.push((
                    format!("/devices/{i}"),
                    format!("`{device}` is not a device (`/dev/x` or `/dev/x:/dev/y[:rwm]`)"),
                ));
            }
        }
        if self.shm_mib == Some(0) {
            out.push(("/shm_mib".into(), "`/dev/shm` needs at least 1 MiB".into()));
        }
        for (i, t) in self.tmpfs.iter().enumerate() {
            if !t.path.starts_with('/') || t.size_mib == 0 {
                out.push((
                    format!("/tmpfs/{i}"),
                    "a tmpfs needs an absolute path and a size of 1 MiB or more".into(),
                ));
            }
        }
        if let Some(signal) = &self.stop_signal
            && !valid_signal(signal)
        {
            out.push((
                "/stop_signal".into(),
                format!("`{signal}` is not a signal name (`SIGTERM`)"),
            ));
        }
        if let Some(name) = &self.hostname
            && !valid_hostname(name)
        {
            out.push(("/hostname".into(), format!("`{name}` is not a host name")));
        }
        for (i, entry) in self.extra_hosts.iter().enumerate() {
            let ok = entry.split_once(':').is_some_and(|(name, addr)| {
                valid_hostname(name) && addr.parse::<std::net::IpAddr>().is_ok()
            });
            if !ok {
                out.push((
                    format!("/extra_hosts/{i}"),
                    format!("`{entry}` is not `name:address`"),
                ));
            }
        }
        for (name, limit) in &self.ulimits {
            if !ULIMITS.contains(&name.as_str()) || limit.soft > limit.hard {
                out.push((
                    format!("/ulimits/{name}"),
                    format!("`{name}` is not a ulimit, or its soft limit is above its hard one"),
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "assertions in tests are the point")]

    use super::{GpuRequest, RuntimeOptions};

    #[test]
    fn options_are_checked_and_privilege_is_read_off_them() {
        let fine: RuntimeOptions = serde_json::from_value(serde_json::json!({
            "cap_add": ["NET_BIND_SERVICE"],
            "sysctls": { "net.core.somaxconn": "1024" },
            "shm_mib": 64,
            "tmpfs": [{ "path": "/scratch", "size_mib": 16 }],
            "init": true,
            "stop_signal": "SIGQUIT",
            "hostname": "web-1",
            "extra_hosts": ["db:10.0.0.5"],
            "ulimits": { "nofile": { "soft": 1024, "hard": 4096 } },
            "read_only_root": true,
        }))
        .unwrap();
        assert!(fine.problems().is_empty(), "{:?}", fine.problems());
        assert!(!fine.needs_privilege());

        let bad: RuntimeOptions = serde_json::from_value(serde_json::json!({
            "cap_add": ["cap_sys_admin", "SYS_ADMIN"],
            "sysctls": { "vm.swappiness": "10" },
            "devices": ["/dev/fuse", "fuse"],
            "stop_signal": "TERM",
            "extra_hosts": ["db"],
            "ulimits": { "nofile": { "soft": 9, "hard": 1 } },
        }))
        .unwrap();
        let pointers: Vec<String> = bad.problems().into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            pointers,
            [
                "/cap_add/0",
                "/sysctls/vm.swappiness",
                "/devices/1",
                "/stop_signal",
                "/extra_hosts/0",
                "/ulimits/nofile",
            ]
        );
        assert!(
            bad.needs_privilege(),
            "SYS_ADMIN and a device need privilege"
        );
        assert!(
            RuntimeOptions {
                privileged: true,
                ..RuntimeOptions::default()
            }
            .needs_privilege()
        );
    }

    #[test]
    fn a_gpu_request_is_all_or_a_count() {
        assert_eq!(
            serde_json::from_value::<GpuRequest>(serde_json::json!("all")).unwrap(),
            GpuRequest::All(super::AllGpus::All)
        );
        assert_eq!(
            serde_json::from_value::<GpuRequest>(serde_json::json!(2)).unwrap(),
            GpuRequest::Count(2)
        );
        assert!(serde_json::from_value::<GpuRequest>(serde_json::json!("some")).is_err());
        assert_eq!(
            serde_json::to_value(GpuRequest::All(super::AllGpus::All)).unwrap(),
            serde_json::json!("all")
        );
    }
}
