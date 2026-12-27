//! Volumes on the node (spec 034 / H13): the `volume.*` commands of
//! [`ever_one_node_proto::volume`].
//!
//! The `dir` driver in the **default pool** is the engine's own named volume `ever-<id>` under
//! its data root (decision 7), labelled [`VOLUME_LABEL`] with the volume's id so the agent only
//! ever acts on One's volumes. Creating one is idempotent; nothing but [`VOLUME_DELETE`] removes
//! one (decision 9), and the engine refuses while a container mounts it. Usage is measured by
//! walking the volume's directory through the host root (read-only in the container packaging),
//! bounded at [`WALK_MAX`] entries. The `image` driver ([`image`]) runs the privileged volume
//! helper (decision 8); an agent without one answers `unsupported` for it. Registered pools
//! answer `unsupported` until they exist.
//!
//! [`VOLUME_DELETE`]: ever_one_node_proto::volume::VOLUME_DELETE

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::volume::{
    DEFAULT_POOL, NodeDriver, Pool, VOLUME_LABEL, VolumeCreate, VolumeFacts, VolumeName,
    VolumeOnNode, VolumeRotate, VolumeRotation, VolumeSnapshotAsk, VolumeSnapshotOnNode,
    valid_name,
};
use serde_json::json;

use crate::engine::{Engine, EngineError, EngineVolume};
use crate::link::CommandHandler;

pub mod image;

/// The most entries a usage walk reads; beyond it the answer says `partial`.
pub const WALK_MAX: u64 = 200_000;

const MIB: u64 = 1024 * 1024;

/// The node's volumes.
pub struct Volumes {
    engine: Arc<dyn Engine>,
    /// Where the host's root is seen (`/` for the binary packaging).
    root: PathBuf,
    /// The `image` driver, where the agent runs the volume helper.
    images: Option<Arc<image::ImageDriver>>,
}

impl std::fmt::Debug for Volumes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Volumes")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// Why a volume command was refused: an error code and what a person reads.
pub type Refusal = (&'static str, String);

impl Volumes {
    /// The volumes of the engine, with the host's root at `root`.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>, root: impl Into<PathBuf>) -> Self {
        Self {
            engine,
            root: root.into(),
            images: None,
        }
    }

    /// The same volumes with the `image` driver.
    #[must_use]
    pub fn with_images(mut self, images: Arc<image::ImageDriver>) -> Self {
        self.images = Some(images);
        self
    }

    /// One's volume `name`, if the engine holds it.
    async fn find(&self, name: &str) -> Result<Option<EngineVolume>, Refusal> {
        Ok(self
            .engine
            .volumes()
            .await
            .map_err(engine)?
            .into_iter()
            .find(|v| v.name == name))
    }

    /// `volume.create`.
    ///
    /// # Errors
    /// See [`ensure`].
    pub async fn create(&self, ask: &VolumeCreate) -> Result<VolumeOnNode, Refusal> {
        ensure(self.engine.as_ref(), self.images.as_deref(), ask).await
    }

    /// `volume.inspect`: the volume with its usage.
    ///
    /// # Errors
    /// `not_found` for a volume that is not One's or does not exist; the engine's refusal.
    pub async fn inspect(&self, name: &str) -> Result<VolumeOnNode, Refusal> {
        let volume = self.ones(name).await?;
        let mut answer = self.held(&volume);
        // An `image` volume is mounted in the host's namespace, which the agent's view of the
        // host may not show: its usage is not walked here.
        if let Some(mountpoint) = volume
            .mountpoint
            .as_ref()
            .filter(|_| !image::is_image(&volume))
        {
            let at = self.host_path(mountpoint);
            let usage = tokio::task::spawn_blocking(move || walk(&at, WALK_MAX))
                .await
                .ok()
                .flatten();
            if let Some(usage) = usage {
                answer.used_bytes = Some(usage.bytes);
                answer.used_inodes = Some(usage.entries);
                answer.partial = usage.partial;
            }
        }
        Ok(answer)
    }

    /// `volume.rekey` (decision 21): see [`image::ImageDriver::rekey`].
    ///
    /// # Errors
    /// No `image` driver on this agent; the driver's refusal.
    pub async fn rekey(&self, ask: &VolumeRotate) -> Result<VolumeRotation, Refusal> {
        self.rotating()?.rekey(self.engine.as_ref(), ask).await
    }

    /// `volume.reencrypt` (decision 21): see [`image::ImageDriver::reencrypt`].
    ///
    /// # Errors
    /// No `image` driver on this agent; the driver's refusal.
    pub async fn reencrypt(&self, ask: &VolumeRotate) -> Result<VolumeRotation, Refusal> {
        self.rotating()?.reencrypt(self.engine.as_ref(), ask).await
    }

    /// `volume.snapshot` (decision 25): see [`image::ImageDriver::snapshot`].
    ///
    /// # Errors
    /// No `image` driver on this agent; the driver's refusal.
    pub async fn snapshot(&self, ask: &VolumeSnapshotAsk) -> Result<VolumeSnapshotOnNode, Refusal> {
        self.snapshots()?.snapshot(self.engine.as_ref(), ask).await
    }

    /// `volume.snapshot_delete`: see [`image::ImageDriver::delete_snapshot`].
    ///
    /// # Errors
    /// No `image` driver on this agent; the driver's refusal.
    pub async fn delete_snapshot(&self, ask: &VolumeSnapshotAsk) -> Result<(), Refusal> {
        self.snapshots()?
            .delete_snapshot(self.engine.as_ref(), ask)
            .await
    }

    /// `volume.restore` (decision 26): see [`image::ImageDriver::restore`].
    ///
    /// # Errors
    /// No `image` driver on this agent; the driver's refusal.
    pub async fn restore(&self, ask: &VolumeSnapshotAsk) -> Result<VolumeOnNode, Refusal> {
        self.snapshots()?.restore(self.engine.as_ref(), ask).await
    }

    /// `volume.wipe` (decision 27): see [`image::ImageDriver::wipe`].
    ///
    /// # Errors
    /// No volume helper on this agent; the driver's refusal.
    pub async fn wipe(&self, name: &str) -> Result<VolumeOnNode, Refusal> {
        self.images
            .as_ref()
            .ok_or_else(|| {
                (
                    ErrorCode::UNSUPPORTED,
                    "this agent runs no volume helper, so it wipes no volume".to_owned(),
                )
            })?
            .wipe(self.engine.as_ref(), name)
            .await
    }

    /// The driver that runs the volume helper, which takes snapshots: copies of images, archives
    /// of the others.
    fn snapshots(&self) -> Result<&Arc<image::ImageDriver>, Refusal> {
        self.images.as_ref().ok_or_else(|| {
            (
                ErrorCode::UNSUPPORTED,
                "this agent runs no volume helper, so it takes no snapshot".to_owned(),
            )
        })
    }

    /// The driver of encrypted volumes, which rotates their keys.
    fn rotating(&self) -> Result<&Arc<image::ImageDriver>, Refusal> {
        self.images.as_ref().ok_or_else(|| {
            (
                ErrorCode::UNSUPPORTED,
                "this agent has no `image` driver, so no encrypted volume to rotate".to_owned(),
            )
        })
    }

    /// `volume.list`: One's volumes, without their usage.
    ///
    /// # Errors
    /// The engine's refusal.
    pub async fn list(&self) -> Result<Vec<VolumeOnNode>, Refusal> {
        Ok(self
            .engine
            .volumes()
            .await
            .map_err(engine)?
            .iter()
            .filter(|v| v.labels.contains_key(VOLUME_LABEL))
            .map(|v| self.held(v))
            .collect())
    }

    /// `v` as `volume.inspect` and `volume.list` answer it: `locked` when it is encrypted and
    /// this agent has not opened it (decision 20).
    fn held(&self, v: &EngineVolume) -> VolumeOnNode {
        let mut on = on_node(v, false);
        on.locked = on.encrypted && !self.images.as_ref().is_some_and(|i| i.is_open(&v.name));
        on
    }

    /// `volume.delete`: `true` when it removed the volume, `false` when it was gone.
    ///
    /// # Errors
    /// `forbidden` for a volume that is not One's, `conflict` while a container mounts it, the
    /// engine's refusal.
    pub async fn delete(&self, name: &str) -> Result<bool, Refusal> {
        let Some(volume) = self.find(name).await? else {
            return Ok(false);
        };
        if !volume.labels.contains_key(VOLUME_LABEL) {
            return Err((
                ErrorCode::FORBIDDEN,
                format!("`{name}` is not One's volume: the agent never deletes it"),
            ));
        }
        if image::is_image(&volume) {
            // The engine volume first (refused while mounted), then the image with the data.
            let Some(images) = &self.images else {
                return Err((
                    ErrorCode::UNSUPPORTED,
                    format!("`{name}` is an `image` volume and this agent runs no volume helper"),
                ));
            };
            match self.engine.remove_volume(name).await {
                Ok(()) | Err(EngineError::NotFound(_)) => {}
                Err(EngineError::Refused(m)) if m.contains("in use") => {
                    return Err((
                        ErrorCode::CONFLICT,
                        format!("`{name}` is mounted: stop its consumers first ({m})"),
                    ));
                }
                Err(e) => return Err(engine(e)),
            }
            let id = volume.labels.get(VOLUME_LABEL).cloned().unwrap_or_default();
            images.delete(name, &id).await?;
            return Ok(true);
        }
        match self.engine.remove_volume(name).await {
            Ok(()) => Ok(true),
            Err(EngineError::NotFound(_)) => Ok(false),
            Err(EngineError::Refused(m)) if m.contains("in use") => Err((
                ErrorCode::CONFLICT,
                format!("`{name}` is mounted: stop its consumers first ({m})"),
            )),
            Err(e) => Err(engine(e)),
        }
    }

    /// `volume.pools`: the default pool (the engine's data root), with its size and free space.
    ///
    /// # Errors
    /// The engine's refusal.
    pub async fn pools(&self) -> Result<Vec<Pool>, Refusal> {
        let Some(root) = self.engine.data_root().await.map_err(engine)? else {
            return Ok(Vec::new());
        };
        let space = crate::facts::space(&self.host_path(&root));
        Ok(vec![Pool {
            name: DEFAULT_POOL.to_owned(),
            path: root,
            fs_type: None,
            capacity_bytes: space.map(|(total, _)| total.saturating_mul(MIB)),
            free_bytes: space.map(|(_, free)| free.saturating_mul(MIB)),
            reflink: None,
            project_quota: None,
            default: true,
        }])
    }

    async fn ones(&self, name: &str) -> Result<EngineVolume, Refusal> {
        self.find(name)
            .await?
            .filter(|v| v.labels.contains_key(VOLUME_LABEL))
            .ok_or_else(|| (ErrorCode::NOT_FOUND, format!("no volume `{name}` of One's")))
    }

    /// `path` on the host, as the agent sees it.
    fn host_path(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
}

/// What this agent can hold (`Facts.extra.volumes`), so One claims the `image` driver, encryption
/// and IO limits for its server only where they work: `image` where the agent runs the volume
/// helper (its container of the agent's image, or in-process in the binary packaging on Linux),
/// with an engine; encryption where the helper has `cryptsetup` (the node image installs it; on the
/// host, its own binary); IO limits on `image` volumes. `None` without an engine.
#[must_use]
pub fn facts(probe: &crate::facts::Probe, engine: bool) -> Option<VolumeFacts> {
    if !engine {
        return None;
    }
    let in_process = probe.root == Path::new("/") && cfg!(target_os = "linux");
    let in_container = probe.root != Path::new("/") && probe.agent_image.is_some();
    let image = in_process || in_container;
    let cryptsetup = in_container
        || [
            "usr/sbin/cryptsetup",
            "sbin/cryptsetup",
            "usr/bin/cryptsetup",
        ]
        .iter()
        .any(|p| probe.root.join(p).exists());
    Some(VolumeFacts {
        drivers: if image {
            vec![NodeDriver::Dir, NodeDriver::Image]
        } else {
            vec![NodeDriver::Dir]
        },
        encryption: image && cryptsetup,
        io_limits: image,
    })
}

/// `facts` with what this agent can hold added (`extra.volumes`).
pub struct WithVolumes<F> {
    facts: F,
    volumes: Option<VolumeFacts>,
}

impl<F> WithVolumes<F> {
    /// `facts`, plus `volumes` when there are any.
    #[must_use]
    pub const fn new(facts: F, volumes: Option<VolumeFacts>) -> Self {
        Self { facts, volumes }
    }
}

#[async_trait]
impl<F: crate::facts::FactsSource> crate::facts::FactsSource for WithVolumes<F> {
    async fn facts(&self) -> ever_one_node_proto::Facts {
        let mut facts = self.facts.facts().await;
        if let Some(volumes) = &self.volumes
            && let Ok(value) = serde_json::to_value(volumes)
        {
            facts
                .extra
                .insert(ever_one_node_proto::volume::FACT.to_owned(), value);
        }
        facts
    }
}

/// Creates the volume `ask` names unless the engine holds it (idempotent): what `volume.create`
/// and an `apply` that names the volume both do. An `image` volume goes to `images`, the driver
/// over the volume helper.
///
/// # Errors
/// An invalid name, a driver or pool this node cannot hold yet, a name another volume holds, or
/// the engine's refusal.
pub async fn ensure(
    engine: &dyn Engine,
    images: Option<&image::ImageDriver>,
    ask: &VolumeCreate,
) -> Result<VolumeOnNode, Refusal> {
    if !valid_name(&ask.name) || ask.name != format!("ever-{}", ask.id) {
        return Err((
            ErrorCode::INVALID,
            format!(
                "`{}` is not the volume name of `{}` (ever-<id>)",
                ask.name, ask.id
            ),
        ));
    }
    if ask.encrypted && ask.driver != NodeDriver::Image {
        return Err((
            ErrorCode::UNSUPPORTED,
            format!(
                "`{}`: only an `image` volume is encrypted on a node (decision 19)",
                ask.name
            ),
        ));
    }
    if ask.driver == NodeDriver::Image {
        let there = engine
            .volumes()
            .await
            .map_err(self::engine)?
            .into_iter()
            .find(|v| v.name == ask.name);
        if let Some(there) = &there
            && there.labels.get(VOLUME_LABEL) != Some(&ask.id)
        {
            return Err((
                ErrorCode::CONFLICT,
                format!(
                    "the engine already holds a volume `{}` that is not this one",
                    ask.name
                ),
            ));
        }
        // A volume that is there keeps its driver: an unencrypted `image` ask (decision 6's
        // default on platform targets) over a `dir` volume answers it as it is, so a default
        // never moves data. An encrypted ask over one is refused by the driver.
        if let Some(there) = &there
            && !image::is_image(there)
            && !ask.encrypted
        {
            return Ok(on_node(there, false));
        }
        let Some(images) = images else {
            return Err((
                ErrorCode::UNSUPPORTED,
                "the image driver needs the volume helper: this agent runs none (set \
                 ONE_AGENT_IMAGE to the agent's image in the container packaging)"
                    .to_owned(),
            ));
        };
        return images.ensure(engine, ask, there.as_ref()).await;
    }
    if let Some(pool) = ask.pool.as_deref().filter(|p| *p != DEFAULT_POOL) {
        return Err((
            ErrorCode::UNSUPPORTED,
            format!("pool `{pool}`: only the default pool holds volumes on this agent yet"),
        ));
    }
    let there = engine
        .volumes()
        .await
        .map_err(self::engine)?
        .into_iter()
        .find(|v| v.name == ask.name);
    if let Some(there) = there {
        if there.labels.get(VOLUME_LABEL) != Some(&ask.id) {
            return Err((
                ErrorCode::CONFLICT,
                format!(
                    "the engine already holds a volume `{}` that is not this one",
                    ask.name
                ),
            ));
        }
        return Ok(on_node(&there, false));
    }
    let labels = BTreeMap::from([(VOLUME_LABEL.to_owned(), ask.id.clone())]);
    let made = engine
        .create_volume(&ask.name, &labels)
        .await
        .map_err(self::engine)?;
    Ok(on_node(&made, true))
}

fn engine(e: EngineError) -> Refusal {
    match e {
        EngineError::NotFound(m) => (ErrorCode::NOT_FOUND, m),
        other => (ErrorCode::FAILED, other.to_string()),
    }
}

fn on_node(volume: &EngineVolume, created: bool) -> VolumeOnNode {
    image::on_node(volume, created)
}

/// What a walk of a directory found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Bytes of the regular files.
    pub bytes: u64,
    /// Files, directories and links below the root.
    pub entries: u64,
    /// Whether the walk stopped at its bound.
    pub partial: bool,
}

/// Walks `root` without following links, reading at most `max` entries; `None` when `root` is
/// not a directory that can be read.
#[must_use]
pub fn walk(root: &Path, max: u64) -> Option<Usage> {
    if !std::fs::symlink_metadata(root).ok()?.is_dir() {
        return None;
    }
    let mut usage = Usage {
        bytes: 0,
        entries: 0,
        partial: false,
    };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if usage.entries >= max {
                usage.partial = true;
                return Some(usage);
            }
            usage.entries += 1;
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                usage.bytes = usage.bytes.saturating_add(meta.len());
            }
        }
    }
    Some(usage)
}

/// The `volume.*` command handlers, over one [`Volumes`].
pub struct VolumeCommand {
    volumes: Arc<Volumes>,
    name: &'static str,
}

impl VolumeCommand {
    /// The handler of `name` (one of [`ever_one_node_proto::volume::COMMANDS`]).
    #[must_use]
    pub const fn new(volumes: Arc<Volumes>, name: &'static str) -> Self {
        Self { volumes, name }
    }
}

fn answer<T: serde::Serialize>(
    result: Result<T, Refusal>,
    wrap: impl FnOnce(T) -> serde_json::Value,
) -> Outcome {
    match result {
        Ok(value) => Outcome::Ok { value: wrap(value) },
        Err((code, message)) => Outcome::error(code, message),
    }
}

#[async_trait]
impl CommandHandler for VolumeCommand {
    async fn handle(&self, command: &Command) -> Outcome {
        use ever_one_node_proto::volume::{
            VOLUME_CREATE, VOLUME_DELETE, VOLUME_INSPECT, VOLUME_LIST, VOLUME_POOLS,
            VOLUME_REENCRYPT, VOLUME_REKEY, VOLUME_RESTORE, VOLUME_SNAPSHOT,
            VOLUME_SNAPSHOT_DELETE, VOLUME_WIPE,
        };
        let named = || serde_json::from_value::<VolumeName>(command.payload.clone());
        let rotate = || serde_json::from_value::<VolumeRotate>(command.payload.clone());
        let snap = || serde_json::from_value::<VolumeSnapshotAsk>(command.payload.clone());
        match self.name {
            VOLUME_CREATE => {
                match serde_json::from_value::<VolumeCreate>(command.payload.clone()) {
                    Ok(ask) => answer(self.volumes.create(&ask).await, |v| json!(v)),
                    Err(_) => {
                        Outcome::error(ErrorCode::INVALID, "the payload is a volume to create")
                    }
                }
            }
            VOLUME_INSPECT => match named() {
                Ok(v) => answer(self.volumes.inspect(&v.name).await, |v| json!(v)),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload names a volume"),
            },
            VOLUME_DELETE => match named() {
                Ok(v) => answer(
                    self.volumes.delete(&v.name).await,
                    |gone| json!({ "deleted": gone }),
                ),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload names a volume"),
            },
            VOLUME_LIST => answer(self.volumes.list().await, |v| json!({ "volumes": v })),
            VOLUME_POOLS => answer(self.volumes.pools().await, |p| json!({ "pools": p })),
            VOLUME_REKEY => match rotate() {
                Ok(ask) => answer(self.volumes.rekey(&ask).await, |r| json!(r)),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload is a volume rotation"),
            },
            VOLUME_REENCRYPT => match rotate() {
                Ok(ask) => answer(self.volumes.reencrypt(&ask).await, |r| json!(r)),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload is a volume rotation"),
            },
            VOLUME_SNAPSHOT => match snap() {
                Ok(ask) => answer(self.volumes.snapshot(&ask).await, |s| json!(s)),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload is a volume snapshot"),
            },
            VOLUME_RESTORE => match snap() {
                Ok(ask) => answer(self.volumes.restore(&ask).await, |v| json!(v)),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload is a volume snapshot"),
            },
            VOLUME_WIPE => match named() {
                Ok(v) => answer(self.volumes.wipe(&v.name).await, |v| json!(v)),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload names a volume"),
            },
            VOLUME_SNAPSHOT_DELETE => match snap() {
                Ok(ask) => answer(
                    self.volumes.delete_snapshot(&ask).await,
                    |()| json!({ "deleted": true }),
                ),
                Err(_) => Outcome::error(ErrorCode::INVALID, "the payload is a volume snapshot"),
            },
            other => Outcome::error(
                ErrorCode::UNSUPPORTED,
                format!("`{other}` is not a volume command"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::volume::VOLUME_CREATE;

    use super::*;
    use crate::engine::FakeEngine;

    fn ask(id: &str) -> VolumeCreate {
        VolumeCreate {
            id: id.to_owned(),
            name: format!("ever-{id}"),
            driver: NodeDriver::Dir,
            pool: None,
            size_mib: 1024,
            part: None,
            encrypted: false,
        }
    }

    fn volumes(engine: &Arc<FakeEngine>) -> Volumes {
        Volumes::new(engine.clone() as Arc<dyn Engine>, "/nonexistent-root")
    }

    /// A `dir` volume that is there keeps its driver when decision 6's default asks for an
    /// unencrypted `image` one (no data moves, and no helper is needed); an encrypted ask over it
    /// is refused, never answered by a plain volume.
    #[tokio::test]
    async fn a_dir_volume_keeps_its_driver_under_the_image_default() {
        let engine = Arc::new(FakeEngine::new());
        let v = volumes(&engine);
        v.create(&ask("res_d")).await.unwrap();
        let image = VolumeCreate {
            driver: NodeDriver::Image,
            ..ask("res_d")
        };
        let kept = v.create(&image).await.unwrap();
        assert_eq!((kept.driver, kept.created), (NodeDriver::Dir, false));
        let encrypted = VolumeCreate {
            encrypted: true,
            ..image.clone()
        };
        let refused = v.create(&encrypted).await.unwrap_err();
        assert_eq!(refused.0, ErrorCode::UNSUPPORTED, "{refused:?}");
        // A new one, without a helper on this agent: the image driver is refused with the reason.
        let new = VolumeCreate {
            driver: NodeDriver::Image,
            ..ask("res_n")
        };
        let refused = v.create(&new).await.unwrap_err();
        assert!(refused.1.contains("ONE_AGENT_IMAGE"), "{refused:?}");
    }

    /// An agent reports the `image` driver, encryption and IO limits only where it runs the volume
    /// helper with an engine.
    #[test]
    fn the_agent_reports_the_volumes_it_can_hold() {
        let mut probe = crate::facts::Probe::at("/nonexistent-host-root");
        assert_eq!(facts(&probe, false), None, "no engine, no volumes");
        let dir_only = facts(&probe, true).unwrap();
        assert_eq!(dir_only.drivers, [NodeDriver::Dir]);
        assert!(!dir_only.encryption && !dir_only.io_limits);
        probe.agent_image = Some("registry.ever.test/node@sha256:1".into());
        let helper = facts(&probe, true).unwrap();
        assert_eq!(helper.drivers, [NodeDriver::Dir, NodeDriver::Image]);
        assert!(helper.encryption && helper.io_limits);
        assert_eq!(
            serde_json::to_value(&helper).unwrap(),
            json!({ "drivers": ["dir", "image"], "encryption": true, "io_limits": true })
        );
    }

    #[tokio::test]
    async fn a_volume_is_created_once_and_answered_after() {
        let engine = Arc::new(FakeEngine::new());
        let v = volumes(&engine);
        let first = v.create(&ask("res_1")).await.unwrap();
        assert!(first.created && first.id.as_deref() == Some("res_1"));
        let again = v.create(&ask("res_1")).await.unwrap();
        assert!(!again.created, "idempotent");
        assert_eq!(v.list().await.unwrap().len(), 1);
        let pools = v.pools().await.unwrap();
        assert_eq!(
            (pools[0].name.as_str(), pools[0].default),
            (DEFAULT_POOL, true)
        );
    }

    #[tokio::test]
    async fn names_drivers_and_pools_this_agent_cannot_hold_are_refused() {
        let engine = Arc::new(FakeEngine::new());
        let v = volumes(&engine);
        let mut wrong = ask("res_1");
        wrong.name = "ever-res_2".into();
        assert_eq!(v.create(&wrong).await.unwrap_err().0, ErrorCode::INVALID);
        let mut image = ask("res_1");
        image.driver = NodeDriver::Image;
        assert_eq!(
            v.create(&image).await.unwrap_err().0,
            ErrorCode::UNSUPPORTED
        );
        let mut pooled = ask("res_1");
        pooled.pool = Some("fast".into());
        assert_eq!(
            v.create(&pooled).await.unwrap_err().0,
            ErrorCode::UNSUPPORTED
        );
        // A volume of that name that is not this one is never taken over.
        engine
            .create_volume("ever-res_9", &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            v.create(&ask("res_9")).await.unwrap_err().0,
            ErrorCode::CONFLICT
        );
        // Control: the default pool by name is fine.
        let mut default = ask("res_1");
        default.pool = Some(DEFAULT_POOL.into());
        assert!(v.create(&default).await.is_ok());
    }

    #[tokio::test]
    async fn only_ones_volumes_are_deleted_and_never_while_mounted() {
        let engine = Arc::new(FakeEngine::new());
        let v = volumes(&engine);
        v.create(&ask("res_1")).await.unwrap();
        engine
            .create_volume("ever-theirs", &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            v.delete("ever-theirs").await.unwrap_err().0,
            ErrorCode::FORBIDDEN
        );
        assert_eq!(
            v.inspect("ever-theirs").await.unwrap_err().0,
            ErrorCode::NOT_FOUND
        );
        assert!(v.delete("ever-res_1").await.unwrap());
        assert!(!v.delete("ever-res_1").await.unwrap(), "gone is a success");
        assert_eq!(
            v.inspect("ever-res_1").await.unwrap_err().0,
            ErrorCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn the_handlers_answer_on_the_wire() {
        let engine = Arc::new(FakeEngine::new());
        let v = Arc::new(volumes(&engine));
        let create = VolumeCommand::new(v.clone(), VOLUME_CREATE);
        let command = |payload| Command {
            id: "cmd_1".into(),
            key: "k".into(),
            name: VOLUME_CREATE.into(),
            payload,
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        };
        let made = create
            .handle(&command(
                json!({ "id": "res_1", "name": "ever-res_1", "size_mib": 64 }),
            ))
            .await;
        assert!(matches!(made, Outcome::Ok { .. }), "{made:?}");
        let bad = create.handle(&command(json!({ "nope": 1 }))).await;
        assert!(matches!(bad, Outcome::Error { .. }), "{bad:?}");
    }

    /// The permission layer counts creating and deleting a volume as writes, so a read-only agent
    /// refuses them (spec 025).
    #[test]
    fn creating_and_deleting_are_writes_and_reading_is_not() {
        use ever_one_node_proto::volume::{
            VOLUME_DELETE, VOLUME_INSPECT, VOLUME_LIST, VOLUME_POOLS,
        };
        let named = |name: &str| Command {
            id: "cmd_1".into(),
            key: "k".into(),
            name: name.into(),
            payload: json!({}),
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        };
        assert!(crate::permissions::writes(&named(VOLUME_CREATE)));
        assert!(crate::permissions::writes(&named(VOLUME_DELETE)));
        for read in [VOLUME_INSPECT, VOLUME_LIST, VOLUME_POOLS] {
            assert!(!crate::permissions::writes(&named(read)), "{read}");
        }
    }

    #[test]
    fn a_walk_counts_files_and_stops_at_its_bound() {
        let dir = std::env::temp_dir().join(format!("one-walk-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("one"), b"12345").unwrap();
        std::fs::write(dir.join("a/b/two"), b"123").unwrap();
        let all = walk(&dir, WALK_MAX).unwrap();
        assert_eq!((all.bytes, all.entries, all.partial), (8, 4, false));
        let bounded = walk(&dir, 2).unwrap();
        assert!(bounded.partial && bounded.entries == 2);
        assert_eq!(
            walk(&dir.join("one"), WALK_MAX),
            None,
            "a file is not a volume"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
