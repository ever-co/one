//! The `image` driver on the node (spec 034 / H13 decisions 6 and 8).
//!
//! An `image` volume is the volume helper's image file `<pool>/ever-<id>.img` (the default pool:
//! [`IMAGE_POOL_DIR`]) mounted at `/var/lib/ever-one/volumes/<id>`, and the engine volume
//! `ever-<id>` bound to that mount point, labelled [`DRIVER_LABEL`]` = image`, so consumers mount
//! it by name like any other volume. The helper runs in-process in the binary packaging and as a
//! one-shot privileged container of the agent's own image otherwise, mounting in the host's
//! namespace.
//!
//! A mount does not outlive the host, and the engine binds the empty mount point when the image is
//! not mounted there: a consumer would then write to the host's disk, outside the volume's size and
//! encryption. So the driver keeps the volumes it opened since the agent started, reopens every
//! `image` volume when the agent starts, and no container starts on one it has not opened.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_node_proto::command::ErrorCode;
use ever_one_node_proto::runtime::{
    NEXT_KEY, SECRET_VALUE, SecretAnswer, SecretAsk, SecretKind, SecretOnNode,
};
use ever_one_node_proto::volume::{
    DEFAULT_POOL, NodeDriver, NodeSnapshotKind, RotationState, VOLUME_LABEL, VolumeCreate,
    VolumeOnNode, VolumeRotate, VolumeRotation, VolumeSnapshotAsk, VolumeSnapshotOnNode,
};

use super::{Refusal, engine as refusal};
use crate::engine::{DeviceThrottle, Engine, EngineVolume, OneShot};
use crate::link::{AskError, Asker};
use crate::volume_helper::{HelperAnswer, HelperOp, Keys, NEEDS_KEY, NO_REFLINK, VOLUMES_DIR};

/// Where the default pool's image files are on the host.
pub const IMAGE_POOL_DIR: &str = "/var/lib/ever-one/pools/default";

/// The label naming a volume's driver; only `image` volumes carry it.
pub const DRIVER_LABEL: &str = "ever.driver";

/// The label of the helper's one-shot containers (never One's workloads).
pub const HELPER_LABEL: &str = "ever.helper";

/// The label of an encrypted `image` volume (decision 19): its key comes from One.
pub const ENCRYPTED_LABEL: &str = "ever.encrypted";

/// How often the agent tries to open the `locked` volumes: well within decision 20's 30 s of the
/// link's return.
pub const UNLOCK_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether the engine volume `v` is an `image` volume.
#[must_use]
pub fn is_image(v: &EngineVolume) -> bool {
    v.labels.get(DRIVER_LABEL).is_some_and(|d| d == "image")
}

/// Whether the engine volume `v` is an encrypted `image` volume.
#[must_use]
pub fn is_encrypted(v: &EngineVolume) -> bool {
    is_image(v) && v.labels.get(ENCRYPTED_LABEL).is_some_and(|e| e == "true")
}

/// Where the driver gets an encrypted volume's keys: One, over the link (`secret.value`, kind
/// `volume_key`), held in memory only.
#[async_trait]
pub trait KeySource: Send + Sync {
    /// The keys of the encrypted volume `id`: its current key and, while a rotation is under way,
    /// the next one.
    ///
    /// # Errors
    /// One did not give them, in words.
    async fn keys(&self, id: &str) -> Result<Keys, String>;

    /// The keys of versions `from_version` and `to_version` of the encrypted volume `id`: a
    /// rotation's, which its rekey and re-encryption take.
    ///
    /// # Errors
    /// One did not give them, in words.
    async fn versions(&self, id: &str, from_version: u32, to_version: u32) -> Result<Keys, String>;
}

/// Encrypted volumes' keys from One over the link: `secret.value` with kind `volume_key` (H04's
/// lease) for the current key, and [`NEXT_KEY`] for a rotation's next one. Nothing is kept: every
/// open asks again, and the helper gets the keys on its standard input.
pub struct LinkKeys(pub Arc<dyn Asker>);

impl LinkKeys {
    async fn lease(&self, id: &str, version: &str) -> Result<String, AskError> {
        let ask = SecretAsk {
            workspace: String::new(),
            resource: id.to_owned(),
            process: String::new(),
            secret: SecretOnNode {
                secret: id.to_owned(),
                release: version.to_owned(),
            },
            kind: SecretKind::VolumeKey,
        };
        let answer = self
            .0
            .ask(SECRET_VALUE, serde_json::to_value(&ask).unwrap_or_default())
            .await?;
        serde_json::from_value::<SecretAnswer>(answer)
            .map(|a| a.value)
            .map_err(|_| AskError::Refused {
                code: ErrorCode::FAILED.to_owned(),
                message: "One's answer is not a key".to_owned(),
            })
    }
}

#[async_trait]
impl KeySource for LinkKeys {
    async fn keys(&self, id: &str) -> Result<Keys, String> {
        let not_given = |e: AskError| {
            format!("the volume `{id}` is encrypted: {NEEDS_KEY}, and One did not give it: {e}")
        };
        let current = self.lease(id, "").await.map_err(not_given)?;
        // No rotation under way: `not_found` (`invalid` from an older One, which reads the ref as a
        // version).
        let next = match self.lease(id, NEXT_KEY).await {
            Ok(key) => Some(key),
            Err(AskError::Refused { code, .. })
                if code == ErrorCode::NOT_FOUND || code == ErrorCode::INVALID =>
            {
                None
            }
            Err(e) => return Err(not_given(e)),
        };
        Ok(Keys {
            current: Some(current),
            next,
        })
    }

    async fn versions(&self, id: &str, from_version: u32, to_version: u32) -> Result<Keys, String> {
        let not_given = |version: u32, e: AskError| {
            format!("the key version {version} of the volume `{id}` was not given: {e}")
        };
        let current = self
            .lease(id, &from_version.to_string())
            .await
            .map_err(|e| not_given(from_version, e))?;
        let next = self
            .lease(id, &to_version.to_string())
            .await
            .map_err(|e| not_given(to_version, e))?;
        Ok(Keys {
            current: Some(current),
            next: Some(next),
        })
    }
}

/// Runs the volume helper.
#[async_trait]
pub trait Helper: Send + Sync {
    /// Runs `op` with `keys` (an encrypted image's, else none); the helper's answer or what went
    /// wrong.
    ///
    /// # Errors
    /// The helper's refusal or failure, in words.
    async fn run(&self, op: &HelperOp, keys: &Keys) -> Result<HelperAnswer, String>;

    /// Whether [`Helper::run_throttled`] throttles: the helper's container does, through the
    /// engine's block IO limits; the helper in the agent's own process does not.
    fn throttles(&self) -> bool {
        false
    }

    /// Runs `op` with `keys`, its reads and writes of `throttle`'s device held to its limits (a
    /// re-encryption, decision 21).
    ///
    /// # Errors
    /// The helper's refusal or failure; a helper that does not throttle refuses.
    async fn run_throttled(
        &self,
        op: &HelperOp,
        keys: &Keys,
        throttle: &DeviceThrottle,
    ) -> Result<HelperAnswer, String> {
        let _ = (op, keys, throttle);
        Err(NOT_THROTTLED.to_owned())
    }
}

/// Why a helper that does not throttle refuses a re-encryption.
pub const NOT_THROTTLED: &str = "a re-encryption runs throttled in the volume helper's \
     container, and this agent runs the helper in its own process (the binary packaging): \
     `volume.rekey` replaces the key slot without one";

/// A re-encryption's rate when the ask names none (decision 21): 50 MiB per second.
pub const DEFAULT_RATE_MIBPS: u32 = 50;

/// The helper in this process: the binary packaging, already in the host's namespace.
#[derive(Debug, Clone, Copy, Default)]
pub struct InProcess;

#[async_trait]
impl Helper for InProcess {
    async fn run(&self, op: &HelperOp, keys: &Keys) -> Result<HelperAnswer, String> {
        let (op, keys) = (op.clone(), keys.clone());
        tokio::task::spawn_blocking(move || {
            crate::volume_helper::run_with(&crate::volume_helper::SystemHost::here(), &op, &keys)
        })
        .await
        .map_err(|e| format!("the volume helper did not finish: {e}"))?
    }
}

/// The helper as a one-shot privileged container of `image` (the agent's own), sharing the host's
/// processes and binding `/dev` and the image's pool.
pub struct InContainer {
    engine: Arc<dyn Engine>,
    image: String,
}

impl InContainer {
    /// The helper in containers of `image`, run by `engine`.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>, image: impl Into<String>) -> Self {
        Self {
            engine,
            image: image.into(),
        }
    }

    /// The container that runs `op` with `keys`, which it reads on its standard input (never in
    /// its command line or environment, which the engine shows).
    ///
    /// # Errors
    /// An image path without a parent directory.
    pub fn spec(&self, op: &HelperOp, keys: &Keys) -> Result<OneShot, String> {
        let pool = op.pool()?;
        let json = serde_json::to_string(op).map_err(|e| e.to_string())?;
        let mut command = vec![
            "ever-node".to_owned(),
            "volume-helper".to_owned(),
            "--host-ns".to_owned(),
        ];
        if !keys.is_empty() {
            command.push("--keys-stdin".into());
        }
        command.push(json);
        Ok(OneShot {
            image: self.image.clone(),
            command,
            // `cryptsetup`'s lock directory is the host's, so two helpers on one image wait for
            // each other.
            binds: vec![
                "/dev:/dev".into(),
                format!("{pool}:{pool}"),
                "/run/cryptsetup:/run/cryptsetup".into(),
            ],
            privileged: true,
            host_pid: true,
            labels: BTreeMap::from([(HELPER_LABEL.to_owned(), "volume".to_owned())]),
            throttles: Vec::new(),
            stdin: (!keys.is_empty()).then(|| crate::engine::SecretInput(keys.to_line())),
            user: None,
        })
    }
}

impl std::fmt::Debug for InContainer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InContainer")
            .field("image", &self.image)
            .finish_non_exhaustive()
    }
}

/// The helper's answer from what its container printed: the last line of JSON on its standard
/// output, `{"error": …}` for a refusal; its standard error when it printed none.
///
/// # Errors
/// The helper's refusal, or its failure with its exit code and standard error.
pub fn read_answer(exit_code: i64, stdout: &str, stderr: &str) -> Result<HelperAnswer, String> {
    let line = stdout.lines().map(str::trim).rfind(|l| l.starts_with('{'));
    if let Some(line) = line {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line)
            && let Some(why) = value.get("error").and_then(serde_json::Value::as_str)
        {
            return Err(format!("the volume helper refused: {why}"));
        }
        if exit_code == 0
            && let Ok(answer) = serde_json::from_str::<HelperAnswer>(line)
        {
            return Ok(answer);
        }
    }
    Err(format!(
        "the volume helper failed (exit {exit_code}): {}",
        stderr.trim().lines().last().unwrap_or("no output")
    ))
}

#[async_trait]
impl Helper for InContainer {
    async fn run(&self, op: &HelperOp, keys: &Keys) -> Result<HelperAnswer, String> {
        let spec = self.spec(op, keys)?;
        let out = self
            .engine
            .run_once(&spec)
            .await
            .map_err(|e| format!("the volume helper did not run: {e}"))?;
        read_answer(out.exit_code, &out.stdout, &out.stderr)
    }

    fn throttles(&self) -> bool {
        true
    }

    async fn run_throttled(
        &self,
        op: &HelperOp,
        keys: &Keys,
        throttle: &DeviceThrottle,
    ) -> Result<HelperAnswer, String> {
        let mut spec = self.spec(op, keys)?;
        spec.throttles.push(throttle.clone());
        let out = self
            .engine
            .run_once(&spec)
            .await
            .map_err(|e| format!("the volume helper did not run: {e}"))?;
        read_answer(out.exit_code, &out.stdout, &out.stderr)
    }
}

/// The `image` driver: the helper and the volumes it opened since the agent started, with the
/// device each is mounted from (what IO limits throttle, decision 11: the loop device, or the
/// mapping of an encrypted one), and where encrypted volumes' keys come from.
pub struct ImageDriver {
    helper: Arc<dyn Helper>,
    open: Mutex<BTreeMap<String, Option<String>>>,
    keys: Mutex<Option<Arc<dyn KeySource>>>,
    rotations: Mutex<BTreeMap<String, Rotating>>,
}

/// A re-encryption this agent ran since it started, by the key version it rotates to.
#[derive(Debug, Clone)]
enum Rotating {
    Running(u32),
    Done(u32),
    Failed(u32, String),
}

impl std::fmt::Debug for ImageDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageDriver")
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

/// The image file and the mount point of the volume `id`.
#[must_use]
pub fn paths(id: &str) -> (String, String) {
    (
        format!("{IMAGE_POOL_DIR}/ever-{id}.img"),
        format!("{VOLUMES_DIR}/{id}"),
    )
}

impl ImageDriver {
    /// The driver over `helper`, with nothing opened yet.
    #[must_use]
    pub fn new(helper: Arc<dyn Helper>) -> Self {
        Self {
            helper,
            open: Mutex::new(BTreeMap::new()),
            keys: Mutex::new(None),
            rotations: Mutex::new(BTreeMap::new()),
        }
    }

    /// Takes encrypted volumes' keys from `source` (the link to One, once it is up).
    pub fn set_key_source(&self, source: Arc<dyn KeySource>) {
        *self.keys.lock().unwrap_or_else(PoisonError::into_inner) = Some(source);
    }

    /// The keys the helper needs for the volume `id`: none unless it is `encrypted`.
    async fn keys_for(&self, id: &str, encrypted: bool) -> Result<Keys, String> {
        if !encrypted {
            return Ok(Keys::default());
        }
        let source = self
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                format!(
                    "the volume `{id}` is encrypted: {NEEDS_KEY}, from One, which is not linked"
                )
            })?;
        source.keys(id).await
    }

    /// Whether this agent opened the volume `name` (so its image is mounted where the engine
    /// binds it).
    #[must_use]
    pub fn is_open(&self, name: &str) -> bool {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(name)
    }

    /// The loop device of the open volume `name`, as the helper last answered it.
    #[must_use]
    pub fn device(&self, name: &str) -> Option<String> {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
            .flatten()
    }

    fn opened(&self, name: &str, device: Option<String>) {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), device);
    }

    /// Creates the `image` volume `ask` names unless the engine holds it, and opens it; one the
    /// engine holds is opened unless it is already (after a failed reopen, the next apply tries
    /// again).
    ///
    /// # Errors
    /// A pool other than the default, the helper's refusal or failure, the engine's refusal.
    pub async fn ensure(
        &self,
        engine: &dyn Engine,
        ask: &VolumeCreate,
        there: Option<&EngineVolume>,
    ) -> Result<VolumeOnNode, Refusal> {
        if let Some(pool) = ask.pool.as_deref().filter(|p| *p != DEFAULT_POOL) {
            return Err((
                ErrorCode::UNSUPPORTED,
                format!("pool `{pool}`: only the default pool holds volumes on this agent yet"),
            ));
        }
        let (image, mountpoint) = paths(&ask.id);
        if let Some(there) = there {
            if !is_image(there) {
                return Err((
                    ErrorCode::CONFLICT,
                    format!(
                        "`{}` is a `dir` volume on this server, not an `image` one",
                        ask.name
                    ),
                ));
            }
            if is_encrypted(there) != ask.encrypted {
                return Err((
                    ErrorCode::CONFLICT,
                    format!(
                        "`{}` is {} on this server; a volume's encryption does not change",
                        ask.name,
                        if ask.encrypted {
                            "unencrypted"
                        } else {
                            "encrypted"
                        }
                    ),
                ));
            }
            if !self.is_open(&ask.name) {
                let keys = self
                    .keys_for(&ask.id, ask.encrypted)
                    .await
                    .map_err(|why| (ErrorCode::FAILED, why))?;
                let answer = self
                    .helper
                    .run(&HelperOp::Open { image, mountpoint }, &keys)
                    .await
                    .map_err(|why| (ErrorCode::FAILED, why))?;
                self.opened(&ask.name, answer.device);
            }
            return Ok(on_node(there, false));
        }
        let keys = self
            .keys_for(&ask.id, ask.encrypted)
            .await
            .map_err(|why| (ErrorCode::FAILED, why))?;
        let answer = self
            .helper
            .run(
                &HelperOp::Create {
                    image,
                    mountpoint: mountpoint.clone(),
                    size_mib: u64::from(ask.size_mib),
                    encrypted: ask.encrypted,
                },
                &keys,
            )
            .await
            .map_err(|why| (ErrorCode::FAILED, why))?;
        self.opened(&ask.name, answer.device.clone());
        let mut labels = BTreeMap::from([
            (VOLUME_LABEL.to_owned(), ask.id.clone()),
            (DRIVER_LABEL.to_owned(), "image".to_owned()),
        ]);
        if ask.encrypted {
            labels.insert(ENCRYPTED_LABEL.to_owned(), "true".to_owned());
        }
        let made = engine
            .create_bound_volume(&ask.name, &labels, &mountpoint)
            .await
            .map_err(refusal)?;
        let mut on = on_node(&made, true);
        on.used_bytes = None;
        on.mountpoint = answer.mountpoint.or(Some(mountpoint));
        Ok(on)
    }

    /// Opens every `image` volume the engine holds (the agent's start): the names that could not
    /// be opened, with why. Those stay closed, and no container starts on them; an encrypted one
    /// without its key ([`NEEDS_KEY`]) is `locked` until [`ImageDriver::unlock`] or an apply that
    /// names it opens it.
    pub async fn reopen(&self, engine: &dyn Engine) -> Vec<(String, String)> {
        self.open_where(engine, |_| true).await
    }

    /// Opens the encrypted `image` volumes that are `locked` (not opened since the agent started,
    /// for want of their key), now that the key may come: the names that still could not be,
    /// with why. The agent runs it every [`UNLOCK_EVERY`], so a volume opens soon after the link
    /// returns (decision 20, A-H13-4); without a locked volume it only lists the engine's volumes.
    pub async fn unlock(&self, engine: &dyn Engine) -> Vec<(String, String)> {
        self.open_where(engine, |v| self.is_locked(v)).await
    }

    /// Whether the engine volume `v` is `locked`: encrypted, and not opened by this agent.
    #[must_use]
    pub fn is_locked(&self, v: &EngineVolume) -> bool {
        is_encrypted(v) && !self.is_open(&v.name)
    }

    async fn open_where(
        &self,
        engine: &dyn Engine,
        wanted: impl Fn(&EngineVolume) -> bool,
    ) -> Vec<(String, String)> {
        let volumes = match engine.volumes().await {
            Ok(v) => v,
            Err(e) => return vec![(String::new(), e.to_string())],
        };
        let mut failed = Vec::new();
        for v in volumes.iter().filter(|v| is_image(v) && wanted(v)) {
            let Some(id) = v.labels.get(VOLUME_LABEL) else {
                continue;
            };
            let (image, mountpoint) = paths(id);
            let opened = match self.keys_for(id, is_encrypted(v)).await {
                Ok(keys) => {
                    self.helper
                        .run(&HelperOp::Open { image, mountpoint }, &keys)
                        .await
                }
                Err(why) => Err(why),
            };
            match opened {
                Ok(answer) => self.opened(&v.name, answer.device),
                Err(why) => failed.push((v.name.clone(), why)),
            }
        }
        failed
    }

    /// `volume.rekey` (decision 21): the key slot of the encrypted volume `ask.name` replaced
    /// online, from the key of `from_version` to that of `to_version`, both leased by version. The
    /// helper's steps are idempotent, so a rerun finishes or confirms it.
    ///
    /// # Errors
    /// Not an encrypted `image` volume of the engine's; keys One did not give; the helper's
    /// refusal or failure.
    pub async fn rekey(
        &self,
        engine: &dyn Engine,
        ask: &VolumeRotate,
    ) -> Result<VolumeRotation, Refusal> {
        let id = encrypted_id(engine, &ask.name).await?;
        let keys = self.versions(&id, ask).await?;
        let (image, mountpoint) = paths(&id);
        self.helper
            .run(&HelperOp::Rekey { image, mountpoint }, &keys)
            .await
            .map_err(|why| (ErrorCode::FAILED, why))?;
        Ok(rotation(ask, RotationState::Done))
    }

    /// `volume.reencrypt` (decision 21): the encrypted volume `ask.name` re-encrypted under a new
    /// master key online, its loop device's reads and writes held to `rate_mibps`, then its key
    /// slot replaced. It outlasts a command, so the first ask opens the volume (either key opens
    /// it), starts the re-encryption and answers `running`; asked again, it answers `running` until
    /// it has finished (`done`), or why it failed once, after which the next ask starts it again. A
    /// re-encryption that stopped resumes where it stopped; one that finished only finishes the key
    /// slot, so an agent restarted meanwhile answers `done` soon.
    ///
    /// # Errors
    /// Not an encrypted `image` volume of the engine's; another rotation under way on it; a helper
    /// that does not throttle ([`NOT_THROTTLED`]); keys One did not give; the open's failure; the
    /// re-encryption's failure, once.
    pub async fn reencrypt(
        self: &Arc<Self>,
        engine: &dyn Engine,
        ask: &VolumeRotate,
    ) -> Result<VolumeRotation, Refusal> {
        if let Some(known) = self.rotation_of(ask)? {
            return Ok(known);
        }
        if !self.helper.throttles() {
            return Err((ErrorCode::UNSUPPORTED, NOT_THROTTLED.to_owned()));
        }
        let id = encrypted_id(engine, &ask.name).await?;
        let keys = self.versions(&id, ask).await?;
        let (image, mountpoint) = paths(&id);
        let opened = self
            .helper
            .run(
                &HelperOp::Open {
                    image: image.clone(),
                    mountpoint: mountpoint.clone(),
                },
                &keys,
            )
            .await
            .map_err(|why| (ErrorCode::FAILED, why))?;
        self.opened(&ask.name, opened.device.clone());
        let device = opened
            .loop_device
            .or(opened.device)
            .ok_or_else(|| (ErrorCode::FAILED, format!("`{}` has no device", ask.name)))?;
        let rate = u64::from(ask.rate_mibps.unwrap_or(DEFAULT_RATE_MIBPS).max(1)) * 1024 * 1024;
        let throttle = DeviceThrottle {
            device,
            read_bps: Some(rate),
            write_bps: Some(rate),
            ..DeviceThrottle::default()
        };
        {
            let mut rotations = self
                .rotations
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(Rotating::Running(_)) = rotations.get(&ask.name) {
                // Another ask started it meanwhile.
                return Ok(rotation(ask, RotationState::Running));
            }
            rotations.insert(ask.name.clone(), Rotating::Running(ask.to_version));
        }
        let (driver, name, to) = (self.clone(), ask.name.clone(), ask.to_version);
        tokio::spawn(async move {
            let done = driver
                .helper
                .run_throttled(&HelperOp::Reencrypt { image, mountpoint }, &keys, &throttle)
                .await;
            let now = match done {
                Ok(_) => Rotating::Done(to),
                Err(why) => {
                    tracing::warn!(volume = %name, error = %why, "volumes: a re-encryption failed");
                    Rotating::Failed(to, why)
                }
            };
            driver
                .rotations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(name, now);
        });
        Ok(rotation(ask, RotationState::Running))
    }

    /// What this agent knows of a re-encryption of `ask.name`: running or done to its version
    /// (answered as is), failed (said once, then forgotten), another version's under way
    /// (refused); `None` when it has none to that version.
    fn rotation_of(&self, ask: &VolumeRotate) -> Result<Option<VolumeRotation>, Refusal> {
        let mut rotations = self
            .rotations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match rotations.get(&ask.name).cloned() {
            Some(Rotating::Running(to)) if to == ask.to_version => {
                Ok(Some(rotation(ask, RotationState::Running)))
            }
            Some(Rotating::Done(to)) if to == ask.to_version => {
                Ok(Some(rotation(ask, RotationState::Done)))
            }
            Some(Rotating::Failed(to, why)) if to == ask.to_version => {
                rotations.remove(&ask.name);
                Err((ErrorCode::FAILED, why))
            }
            Some(Rotating::Running(to)) => Err((
                ErrorCode::CONFLICT,
                format!(
                    "a re-encryption of `{}` to key version {to} is under way",
                    ask.name
                ),
            )),
            _ => Ok(None),
        }
    }

    /// A rotation's two keys for the volume `id`, from One.
    async fn versions(&self, id: &str, ask: &VolumeRotate) -> Result<Keys, Refusal> {
        let source = self
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                (
                    ErrorCode::FAILED,
                    format!("the volume `{id}` is rotated with keys from One, which is not linked"),
                )
            })?;
        source
            .versions(id, ask.from_version, ask.to_version)
            .await
            .map_err(|why| (ErrorCode::FAILED, why))
    }

    /// `volume.snapshot` (decision 25): the snapshot `ask.snapshot` of the volume `ask.name`. An
    /// `image` volume's is `native`, a copy by reference of its file (an encrypted one stays
    /// encrypted; no key is needed, the copy is of the image as it is on disk). Where the pool
    /// cannot copy by reference, and for a `dir` volume, it is an `archive` of the volume's tree
    /// in the pool's `.snapshots/`, an encrypted volume's under its key; an `image`
    /// volume is archived only while it is open.
    ///
    /// # Errors
    /// Not a volume of One's on this server; the key One did not give; the helper's failure.
    pub async fn snapshot(
        &self,
        engine: &dyn Engine,
        ask: &VolumeSnapshotAsk,
    ) -> Result<VolumeSnapshotOnNode, Refusal> {
        let volumes = engine.volumes().await.map_err(refusal)?;
        let v = volumes
            .iter()
            .find(|v| v.name == ask.name && v.labels.contains_key(VOLUME_LABEL))
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    format!("no volume `{}` of One's is on this server", ask.name),
                )
            })?;
        let id = v.labels[VOLUME_LABEL].clone();
        let failed = |why: String| (ErrorCode::FAILED, why);
        let (source, mounted, keys) = if is_image(v) {
            let (image, mountpoint) = paths(&id);
            let native = self
                .helper
                .run(
                    &HelperOp::Snapshot {
                        image,
                        mountpoint: mountpoint.clone(),
                        snapshot: ask.snapshot.clone(),
                    },
                    &Keys::default(),
                )
                .await;
            match native {
                Ok(answer) => return taken(ask, answer, NodeSnapshotKind::Native),
                Err(why) if why.contains(NO_REFLINK) => {}
                Err(why) => return Err(failed(why)),
            }
            let keys = self.keys_for(&id, is_encrypted(v)).await.map_err(failed)?;
            let current = Keys {
                current: keys.current,
                next: None,
            };
            (mountpoint, true, current)
        } else {
            let data = v.mountpoint.clone().ok_or_else(|| {
                failed(format!(
                    "the engine names no directory for the volume `{}`",
                    ask.name
                ))
            })?;
            (data, false, Keys::default())
        };
        let answer = self
            .helper
            .run(
                &HelperOp::Archive {
                    pool: IMAGE_POOL_DIR.to_owned(),
                    name: ask.name.clone(),
                    source,
                    mounted,
                    snapshot: ask.snapshot.clone(),
                },
                &keys,
            )
            .await
            .map_err(failed)?;
        taken(ask, answer, NodeSnapshotKind::Archive)
    }

    /// `volume.restore` (decision 26, into the same volume): the volume `ask.name`'s content
    /// replaced by its snapshot `ask.snapshot`. A `native` one (an `image` volume's copy) replaces
    /// the closed image, which is then opened again (an encrypted one with its key, which must be
    /// the one the snapshot was taken under). An `archive` replaces the tree: a `dir`
    /// volume's directory, or an `image` volume's opened filesystem, the archive opened with the
    /// volume's current key. Refused while a running container mounts it: its consumers are
    /// stopped first.
    ///
    /// # Errors
    /// Not a volume of One's on this server; a `native` snapshot of a `dir` volume; a running
    /// consumer (`conflict`); no such snapshot; the key One did not give; the helper's failure
    /// (a `native` restore then leaves the volume closed, an archive's a tree to restore again).
    pub async fn restore(
        &self,
        engine: &dyn Engine,
        ask: &VolumeSnapshotAsk,
    ) -> Result<VolumeOnNode, Refusal> {
        let volumes = engine.volumes().await.map_err(refusal)?;
        let v = volumes
            .iter()
            .find(|v| v.name == ask.name && v.labels.contains_key(VOLUME_LABEL))
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    format!("no volume `{}` of One's is on this server", ask.name),
                )
            })?;
        let native = ask.kind == NodeSnapshotKind::Native;
        if native && !is_image(v) {
            return Err((
                ErrorCode::UNSUPPORTED,
                format!(
                    "`{}` is a `dir` volume: its snapshots are archives, not copies",
                    ask.name
                ),
            ));
        }
        let users = engine.volume_users(&ask.name).await.map_err(refusal)?;
        if !users.is_empty() {
            return Err((
                ErrorCode::CONFLICT,
                format!(
                    "`{}` is mounted by {}: stop its consumers before restoring it",
                    ask.name,
                    users.join(", ")
                ),
            ));
        }
        let failed = |why: String| (ErrorCode::FAILED, why);
        let from_archive = |into: String, mounted: bool| HelperOp::RestoreArchive {
            pool: IMAGE_POOL_DIR.to_owned(),
            name: ask.name.clone(),
            into,
            mounted,
            snapshot: ask.snapshot.clone(),
        };
        if !is_image(v) {
            let data = v.mountpoint.clone().ok_or_else(|| {
                failed(format!(
                    "the engine names no directory for the volume `{}`",
                    ask.name
                ))
            })?;
            self.helper
                .run(&from_archive(data, false), &Keys::default())
                .await
                .map_err(failed)?;
            return Ok(on_node(v, false));
        }
        let id = v.labels[VOLUME_LABEL].clone();
        let keys = self.keys_for(&id, is_encrypted(v)).await.map_err(failed)?;
        let (image, mountpoint) = paths(&id);
        if native {
            // Closed while it is replaced: nothing is open until it is opened again.
            self.open
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&ask.name);
            self.helper
                .run(
                    &HelperOp::Restore {
                        image: image.clone(),
                        mountpoint: mountpoint.clone(),
                        snapshot: ask.snapshot.clone(),
                    },
                    &Keys::default(),
                )
                .await
                .map_err(failed)?;
        }
        // Open (again): an archive is restored into the opened filesystem.
        let answer = self
            .helper
            .run(
                &HelperOp::Open {
                    image,
                    mountpoint: mountpoint.clone(),
                },
                &keys,
            )
            .await
            .map_err(failed)?;
        self.opened(&ask.name, answer.device);
        if !native {
            let current = Keys {
                current: keys.current,
                next: None,
            };
            self.helper
                .run(&from_archive(mountpoint, true), &current)
                .await
                .map_err(failed)?;
        }
        Ok(on_node(v, false))
    }

    /// `volume.wipe` (decision 27, `volumes.reset`): every file in the volume `name`
    /// removed, the volume kept. A `dir` volume's directory is emptied; an `image` volume is opened
    /// (again, with its key) and its filesystem emptied, so its size, filesystem and encryption
    /// stay. Refused while a running container mounts it: its consumers are stopped first.
    ///
    /// # Errors
    /// Not a volume of One's on this server; a running consumer (`conflict`); the key One did not
    /// give; the helper's failure (the volume is then partly emptied, and a wipe again finishes).
    pub async fn wipe(&self, engine: &dyn Engine, name: &str) -> Result<VolumeOnNode, Refusal> {
        let volumes = engine.volumes().await.map_err(refusal)?;
        let v = volumes
            .iter()
            .find(|v| v.name == name && v.labels.contains_key(VOLUME_LABEL))
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    format!("no volume `{name}` of One's is on this server"),
                )
            })?;
        let users = engine.volume_users(name).await.map_err(refusal)?;
        if !users.is_empty() {
            return Err((
                ErrorCode::CONFLICT,
                format!(
                    "`{name}` is mounted by {}: stop its consumers before wiping it",
                    users.join(", ")
                ),
            ));
        }
        let failed = |why: String| (ErrorCode::FAILED, why);
        let wipe = |into: String, mounted: bool| HelperOp::Wipe {
            pool: IMAGE_POOL_DIR.to_owned(),
            name: name.to_owned(),
            into,
            mounted,
        };
        if !is_image(v) {
            let data = v.mountpoint.clone().ok_or_else(|| {
                failed(format!(
                    "the engine names no directory for the volume `{name}`"
                ))
            })?;
            self.helper
                .run(&wipe(data, false), &Keys::default())
                .await
                .map_err(failed)?;
            return Ok(on_node(v, false));
        }
        let id = v.labels[VOLUME_LABEL].clone();
        let keys = self.keys_for(&id, is_encrypted(v)).await.map_err(failed)?;
        let (image, mountpoint) = paths(&id);
        let answer = self
            .helper
            .run(
                &HelperOp::Open {
                    image,
                    mountpoint: mountpoint.clone(),
                },
                &keys,
            )
            .await
            .map_err(failed)?;
        self.opened(name, answer.device);
        self.helper
            .run(&wipe(mountpoint, true), &Keys::default())
            .await
            .map_err(failed)?;
        Ok(on_node(v, false))
    }

    /// `volume.snapshot_delete`: the snapshot's file removed, a copy or an archive; one already
    /// gone is fine.
    ///
    /// # Errors
    /// Not a volume of One's on this server; the helper's failure.
    pub async fn delete_snapshot(
        &self,
        engine: &dyn Engine,
        ask: &VolumeSnapshotAsk,
    ) -> Result<(), Refusal> {
        let volumes = engine.volumes().await.map_err(refusal)?;
        let v = volumes
            .iter()
            .find(|v| v.name == ask.name && v.labels.contains_key(VOLUME_LABEL))
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    format!("no volume `{}` of One's is on this server", ask.name),
                )
            })?;
        let op = if is_image(v) {
            let (image, mountpoint) = paths(&v.labels[VOLUME_LABEL]);
            HelperOp::DeleteSnapshot {
                image,
                mountpoint,
                snapshot: ask.snapshot.clone(),
            }
        } else {
            HelperOp::DeleteArchive {
                pool: IMAGE_POOL_DIR.to_owned(),
                name: ask.name.clone(),
                snapshot: ask.snapshot.clone(),
            }
        };
        self.helper
            .run(&op, &Keys::default())
            .await
            .map(|_| ())
            .map_err(|why| (ErrorCode::FAILED, why))
    }

    /// Removes the data of the `image` volume `name` (`id`): its engine volume is already gone.
    ///
    /// # Errors
    /// The helper's refusal or failure.
    pub async fn delete(&self, name: &str, id: &str) -> Result<(), Refusal> {
        let (image, mountpoint) = paths(id);
        self.helper
            .run(&HelperOp::Delete { image, mountpoint }, &Keys::default())
            .await
            .map_err(|why| (ErrorCode::FAILED, why))?;
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
        Ok(())
    }
}

/// The node's answer for the snapshot the helper took (`answer`), kept as `kind`.
fn taken(
    ask: &VolumeSnapshotAsk,
    answer: HelperAnswer,
    kind: NodeSnapshotKind,
) -> Result<VolumeSnapshotOnNode, Refusal> {
    let location_ref = answer
        .snapshot
        .ok_or_else(|| (ErrorCode::FAILED, "the helper named no snapshot".to_owned()))?;
    Ok(VolumeSnapshotOnNode {
        name: ask.name.clone(),
        snapshot: ask.snapshot.clone(),
        location_ref,
        size_bytes: Some(answer.size_mib.saturating_mul(1024 * 1024)),
        created: answer.created,
        kind,
    })
}

/// The id of the encrypted `image` volume `name` the engine holds.
async fn encrypted_id(engine: &dyn Engine, name: &str) -> Result<String, Refusal> {
    let volumes = engine.volumes().await.map_err(refusal)?;
    let v = volumes.iter().find(|v| v.name == name).ok_or_else(|| {
        (
            ErrorCode::NOT_FOUND,
            format!("no volume `{name}` is on this server"),
        )
    })?;
    if !is_encrypted(v) {
        return Err((
            ErrorCode::INVALID,
            format!("`{name}` is not an encrypted `image` volume: it has no key to rotate"),
        ));
    }
    v.labels.get(VOLUME_LABEL).cloned().ok_or_else(|| {
        (
            ErrorCode::NOT_FOUND,
            format!("`{name}` is not One's volume"),
        )
    })
}

fn rotation(ask: &VolumeRotate, state: RotationState) -> VolumeRotation {
    VolumeRotation {
        name: ask.name.clone(),
        to_version: ask.to_version,
        state,
    }
}

/// `v` as `volume.*` answers it.
#[must_use]
pub fn on_node(v: &EngineVolume, created: bool) -> VolumeOnNode {
    VolumeOnNode {
        name: v.name.clone(),
        id: v.labels.get(VOLUME_LABEL).cloned(),
        driver: if is_image(v) {
            NodeDriver::Image
        } else {
            NodeDriver::Dir
        },
        pool: DEFAULT_POOL.to_owned(),
        mountpoint: v.mountpoint.clone(),
        created,
        used_bytes: None,
        used_inodes: None,
        partial: false,
        mounted_by: Vec::new(),
        encrypted: is_encrypted(v),
        locked: false,
    }
}

#[cfg(test)]
mod tests;
