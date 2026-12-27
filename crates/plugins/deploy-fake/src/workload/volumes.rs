//! The fake's volumes (spec 034 / H13): named volumes' data, kept per target by data name
//! (`WorkloadVolume::data_name`), and the [`VolumeTarget`] verbs over it.
//!
//! An apply creates a named volume's data and grows it; nothing an apply or a destroy does removes
//! it (decision 9): only [`VolumeTarget::delete`] does. A process reads and writes files through
//! its mounts ([`WorkloadFake::write_file`], [`WorkloadFake::read_file`]): a named volume's files
//! live in its data, a tmpfs's and the container's own in the process, gone when it is replaced.
//! Snapshots are archives kept beside the data; restore and delete refuse while a process mounts
//! the volume. The profile's faults apply to every verb, as to the workload verbs.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_deploy_api::mount_paths::{is_within, normalize_absolute};
use ever_one_deploy_api::volume_target::{
    ConsumerMount, RestoreSpec, Snapshot, SnapshotKind, SnapshotLocation, SnapshotSpec,
    VolumeCapabilities, VolumeDriver, VolumeInfo, VolumeLocation, VolumeRef, VolumeState,
    VolumeTarget,
};
use ever_one_deploy_api::workload::{VolumeKind, Workload};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetError, TargetKind, TargetRow,
};

use super::{Fault, Stored, TargetState, WorkloadFake, subject_key};

const MIB: u64 = 1024 * 1024;

/// One named volume's data.
#[derive(Debug, Clone, Default)]
pub(super) struct Data {
    size_mib: u32,
    files: BTreeMap<String, Vec<u8>>,
    snapshots: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

impl Data {
    fn used_bytes(&self) -> u64 {
        self.files
            .values()
            .map(|f| u64::try_from(f.len()).unwrap_or(u64::MAX))
            .sum()
    }
}

/// The named volumes of `desired`, by data name, with their size in MiB.
fn named(subject: &Subject, desired: &Workload) -> Vec<(String, u32)> {
    desired
        .volumes
        .iter()
        .filter_map(|v| {
            v.data_name(&subject.resource)
                .map(|name| (name, v.size_mib.unwrap_or(1024)))
        })
        .collect()
}

/// Why `desired` cannot be applied over the data the target holds: a named volume asked to shrink
/// (decision 24).
pub(super) fn shrinks(
    state: &TargetState,
    subject: &Subject,
    desired: &Workload,
) -> Option<String> {
    named(subject, desired)
        .into_iter()
        .find_map(|(name, size)| {
            let now = state.data.get(&name)?.size_mib;
            (size < now).then(|| {
                format!(
                    "volume `{name}` holds {now} MiB and cannot shrink to {size} MiB: volumes only \
                 grow (clone it into a smaller one instead)"
                )
            })
        })
}

/// Creates the named volumes of `desired` that have no data yet, and grows the others.
pub(super) fn provision(state: &mut TargetState, subject: &Subject, desired: &Workload) {
    for (name, size) in named(subject, desired) {
        let data = state.data.entry(name).or_default();
        data.size_mib = data.size_mib.max(size);
    }
}

/// Who mounts the data `name` now, over every workload the target holds.
fn consumers(state: &TargetState, name: &str) -> Vec<ConsumerMount> {
    let mut out = Vec::new();
    for stored in state.subjects.values() {
        let Some(workload) = &stored.applied else {
            continue;
        };
        let Some(subject) = &stored.subject else {
            continue;
        };
        // A process stopped (H03's stop: 0 replicas, no autoscaling) runs nothing that mounts.
        for process in workload
            .processes
            .iter()
            .filter(|p| p.replicas > 0 || p.autoscale.is_some())
        {
            for mount in &process.mounts {
                let mounted = workload.volumes.iter().any(|v| {
                    v.name == mount.volume
                        && v.data_name(&subject.resource).as_deref() == Some(name)
                });
                if mounted {
                    out.push(ConsumerMount {
                        resource: subject.resource.clone(),
                        process: process.name.clone(),
                        path: mount.path.clone(),
                        read_only: mount.read_only,
                    });
                }
            }
        }
    }
    out
}

/// Where a path inside a process lands.
enum Place {
    /// A file of a named volume's data, and whether the mount is read-only.
    Data(String, String, bool),
    /// A file of a file volume (read-only), with its content.
    Config(Option<Vec<u8>>),
    /// The process's own: its container or a tmpfs, gone when it is replaced.
    Own(String),
}

fn place(stored: &Stored, subject: &Subject, process: &str, path: &str) -> Result<Place, String> {
    let path = normalize_absolute(path).map_err(|e| format!("`{path}` {e}"))?;
    let proc = stored
        .procs
        .get(process)
        .filter(|p| p.ready > 0)
        .ok_or_else(|| format!("process `{process}` has no running replica"))?;
    let spec = &proc.now.spec;
    let workload = stored.applied.as_ref();
    // The deepest mount holding the path.
    let mount = spec
        .mounts
        .iter()
        .filter_map(|m| normalize_absolute(&m.path).ok().map(|at| (at, m)))
        .filter(|(at, _)| is_within(&path, at))
        .max_by_key(|(at, _)| at.len());
    let Some((at, mount)) = mount else {
        return Ok(Place::Own(path));
    };
    let below = path[at.len()..].trim_start_matches('/').to_owned();
    let volume = workload
        .and_then(|w| w.volumes.iter().find(|v| v.name == mount.volume))
        .ok_or_else(|| format!("no volume `{}` in the workload", mount.volume))?;
    Ok(match volume.kind {
        VolumeKind::Named => {
            let name = volume.data_name(&subject.resource).unwrap_or_default();
            let below = match &mount.sub_path {
                Some(sub) => format!("{}/{below}", sub.trim_end_matches('/')),
                None => below,
            };
            Place::Data(name, below, mount.read_only)
        }
        VolumeKind::File => Place::Config(
            volume
                .files
                .iter()
                .find(|f| f.path == below)
                .and_then(|f| f.content.clone())
                .map(String::into_bytes),
        ),
        VolumeKind::Tmpfs | VolumeKind::Bind => Place::Own(path),
    })
}

impl WorkloadFake {
    /// Writes `content` at `path` through `process`'s mounts, as the process would.
    ///
    /// # Errors
    /// The process does not run, the path is not absolute, or it is on a read-only mount.
    pub fn write_file(
        &self,
        target: &str,
        subject: &Subject,
        process: &str,
        path: &str,
        content: &[u8],
    ) -> Result<(), String> {
        let mut all = self.lock();
        let state = all.get_mut(target).ok_or("no such target")?;
        let key = subject_key(subject);
        let stored = state
            .subjects
            .get(&key)
            .ok_or("nothing runs for the subject")?;
        match place(stored, subject, process, path)? {
            Place::Config(_) => Err(format!("`{path}` is on a read-only file volume")),
            Place::Data(_, _, true) => Err(format!("`{path}` is on a read-only mount")),
            Place::Data(name, below, false) => {
                state
                    .data
                    .entry(name)
                    .or_default()
                    .files
                    .insert(below, content.to_vec());
                Ok(())
            }
            Place::Own(path) => {
                if let Some(proc) = state
                    .subjects
                    .get_mut(&key)
                    .and_then(|s| s.procs.get_mut(process))
                {
                    proc.scratch.insert(path, content.to_vec());
                }
                Ok(())
            }
        }
    }

    /// Reads the file at `path` through `process`'s mounts; `None` when there is none.
    ///
    /// # Errors
    /// The process does not run, or the path is not absolute.
    pub fn read_file(
        &self,
        target: &str,
        subject: &Subject,
        process: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let all = self.lock();
        let state = all.get(target).ok_or("no such target")?;
        let stored = state
            .subjects
            .get(&subject_key(subject))
            .ok_or("nothing runs for the subject")?;
        Ok(match place(stored, subject, process, path)? {
            Place::Config(content) => content,
            Place::Data(name, below, _) => state
                .data
                .get(&name)
                .and_then(|d| d.files.get(&below))
                .cloned(),
            Place::Own(path) => stored
                .procs
                .get(process)
                .and_then(|p| p.scratch.get(&path))
                .cloned(),
        })
    }

    /// The data names the target holds, for tests.
    #[must_use]
    pub fn volume_names(&self, target: &str) -> Vec<String> {
        self.lock()
            .get(target)
            .map(|s| s.data.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn with_data<T>(
        &self,
        target: &TargetRow,
        volume: &VolumeRef,
        then: impl FnOnce(&mut TargetState, &str) -> Result<T, TargetError>,
    ) -> Result<T, TargetError> {
        let mut all = self.lock();
        let state = all.entry(target.id.clone()).or_default();
        then(state, &volume.external_name)
    }
}

fn missing(name: &str) -> TargetError {
    TargetError::Invalid(format!("no volume `{name}` on this target"))
}

/// The share of every volume's size a test says is used (`volume_fill_percent` in the target's
/// config, 0 to 100): a volume filled without writing its bytes (spec 034 A-H13-13).
fn fill_percent(target: &TargetRow) -> Option<u64> {
    target
        .config
        .get("volume_fill_percent")
        .and_then(serde_json::Value::as_u64)
        .map(|p| p.min(100))
}

fn info(state: &TargetState, name: &str, fill: Option<u64>) -> Result<VolumeInfo, TargetError> {
    let data = state.data.get(name).ok_or_else(|| missing(name))?;
    let size = u64::from(data.size_mib) * MIB;
    Ok(VolumeInfo {
        state: VolumeState::Available,
        size_bytes: Some(size),
        used_bytes: Some(data.used_bytes().max(fill.map_or(0, |p| size / 100 * p))),
        used_inodes: Some(u64::try_from(data.files.len()).unwrap_or(u64::MAX)),
        node: None,
        key_version: None,
        consumers: consumers(state, name),
    })
}

fn unmounted(state: &TargetState, name: &str, verb: &str) -> Result<(), TargetError> {
    let mounted = consumers(state, name);
    if mounted.is_empty() {
        Ok(())
    } else {
        Err(TargetError::Invalid(format!(
            "volume `{name}` is mounted by {}: stop its consumers before a {verb}",
            mounted
                .iter()
                .map(|c| format!("`{}`", c.process))
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
}

#[async_trait]
impl VolumeTarget for WorkloadFake {
    fn kind(&self) -> TargetKind {
        TargetKind::Fake
    }

    fn capabilities(&self, target: &TargetRow) -> VolumeCapabilities {
        // A target whose stated capabilities hold no volumes has no volume verbs either.
        if !ever_one_deploy_api::workload_target::WorkloadTarget::capabilities(self, target)
            .volumes
            .any()
        {
            return VolumeCapabilities::default();
        }
        VolumeCapabilities {
            drivers: vec![VolumeDriver::Fake],
            snapshots: vec![SnapshotKind::Archive],
            restore: true,
            streams: false,
            rekey: false,
            reencrypt: false,
            wipe: true,
        }
    }

    async fn inspect(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
    ) -> Result<VolumeInfo, TargetError> {
        self.gate(target, false).await?;
        let fill = fill_percent(target);
        self.with_data(target, volume, |state, name| info(state, name, fill))
    }

    async fn locate(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
    ) -> Result<VolumeLocation, TargetError> {
        self.gate(target, false).await?;
        self.with_data(target, volume, |state, name| {
            let at = info(state, name, None)?;
            Ok(VolumeLocation {
                target: target.id.clone(),
                node: None,
                engine_name: Some(name.to_owned()),
                pvc: None,
                namespace: None,
                consumers: at.consumers,
                owner_uid: None,
                state: at.state,
            })
        })
    }

    async fn delete(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        _key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        let fault = self.gate(target, true).await?;
        self.with_data(target, volume, |state, name| {
            unmounted(state, name, "delete")?;
            if state.data.remove(name).is_some() {
                state.effects.deleted += 1;
            }
            Ok(())
        })?;
        lost(fault)
    }

    async fn snapshot(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: &SnapshotSpec,
    ) -> Result<Snapshot, TargetError> {
        let fault = self.gate(target, true).await?;
        let snapshot = self.with_data(target, volume, |state, name| {
            let data = state.data.get_mut(name).ok_or_else(|| missing(name))?;
            let files = data
                .snapshots
                .entry(spec.id.clone())
                .or_insert_with(|| data.files.clone());
            let size = files
                .values()
                .map(|f| u64::try_from(f.len()).unwrap_or(u64::MAX))
                .sum();
            Ok(Snapshot {
                id: spec.id.clone(),
                kind: SnapshotKind::Archive,
                location: SnapshotLocation::Node,
                location_ref: format!("{name}/.snapshots/{}", spec.id),
                size_bytes: Some(size),
                consistency: spec.consistency,
                key_version: None,
            })
        })?;
        lost(fault)?;
        Ok(snapshot)
    }

    async fn restore(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        spec: &RestoreSpec,
    ) -> Result<(), TargetError> {
        let fault = self.gate(target, true).await?;
        self.with_data(target, volume, |state, name| {
            let files = state
                .data
                .get(name)
                .and_then(|d| d.snapshots.get(&spec.snapshot.id))
                .cloned()
                .ok_or_else(|| {
                    TargetError::Invalid(format!(
                        "volume `{name}` has no snapshot `{}`",
                        spec.snapshot.id
                    ))
                })?;
            let into = spec
                .into
                .as_ref()
                .map_or(name, |v| v.external_name.as_str());
            unmounted(state, into, "restore")?;
            let size = state.data.get(name).map_or(0, |d| d.size_mib);
            let dest = state.data.entry(into.to_owned()).or_default();
            dest.size_mib = dest.size_mib.max(size);
            dest.files = files;
            Ok(())
        })?;
        lost(fault)
    }

    async fn list(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
    ) -> Result<Vec<ever_one_deploy_api::volume_target::ListedVolume>, TargetError> {
        self.gate(target, false).await?;
        let all = self.lock();
        Ok(all.get(&target.id).map_or_else(Vec::new, |state| {
            state
                .data
                .iter()
                .map(
                    |(name, data)| ever_one_deploy_api::volume_target::ListedVolume {
                        external_name: name.clone(),
                        // A volume resource's engine name is `ever-<resource>` (H05 decision 4);
                        // an app's own named volume (`ever-<resource>-<name>`) names none.
                        resource: name
                            .strip_prefix("ever-")
                            .filter(|r| r.starts_with("res_") && !r.contains('-'))
                            .map(str::to_owned),
                        size_bytes: Some(u64::from(data.size_mib) * MIB),
                        encrypted: false,
                    },
                )
                .collect()
        }))
    }

    async fn wipe(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
    ) -> Result<(), TargetError> {
        let fault = self.gate(target, true).await?;
        self.with_data(target, volume, |state, name| {
            unmounted(state, name, "wipe")?;
            state
                .data
                .get_mut(name)
                .ok_or_else(|| missing(name))?
                .files
                .clear();
            Ok(())
        })?;
        lost(fault)
    }

    async fn delete_snapshot(
        &self,
        _cx: &TargetCx,
        target: &TargetRow,
        volume: &VolumeRef,
        snapshot: &Snapshot,
    ) -> Result<(), TargetError> {
        let fault = self.gate(target, true).await?;
        self.with_data(target, volume, |state, name| {
            if let Some(data) = state.data.get_mut(name) {
                data.snapshots.remove(&snapshot.id);
            }
            Ok(())
        })?;
        lost(fault)
    }
}

/// A lost answer after the call took effect (the profile's `LoseAnswer`).
fn lost(fault: Fault) -> Result<(), TargetError> {
    if fault == Fault::LoseAnswer {
        Err(TargetError::Transient("the answer was lost".into()))
    } else {
        Ok(())
    }
}
