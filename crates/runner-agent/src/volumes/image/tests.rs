//! The `image` driver against the fake engine and a fake helper; its container's spec and the
//! helper's answers as a container prints them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ever_one_node_proto::volume::{
    NodeDriver, RotationState, VOLUME_LABEL, VolumeCreate, VolumeRotate,
};

use super::{
    DRIVER_LABEL, Helper, ImageDriver, InContainer, KeySource, LinkKeys, NOT_THROTTLED,
    is_encrypted, paths, read_answer,
};
use crate::engine::{Engine as _, FakeEngine, OneShotOutput, SecretInput};
use crate::link::{AskError, Asker};
use crate::volume_helper::{HelperAnswer, HelperOp, Keys, NEEDS_KEY, needs_key};

/// A helper that records what it ran; opening the images in `refused` fails. With `throttling`
/// it runs re-encryptions as the helper's container does (else it is the in-process helper,
/// which refuses them); a re-encryption waits for `hold` when set, and fails with `failing`.
#[derive(Default)]
struct FakeHelper {
    ran: Mutex<Vec<String>>,
    refused: Mutex<BTreeSet<String>>,
    throttling: bool,
    hold: Mutex<Option<Arc<tokio::sync::Notify>>>,
    failing: Mutex<Option<String>>,
}

impl FakeHelper {
    fn ran(&self) -> Vec<String> {
        std::mem::take(&mut *self.ran.lock().unwrap())
    }
}

#[async_trait]
impl Helper for FakeHelper {
    async fn run(&self, op: &HelperOp, keys: &Keys) -> Result<HelperAnswer, String> {
        let (image, mountpoint) = op.paths();
        let keyed = match (op, &keys.current) {
            (
                HelperOp::Create {
                    encrypted: true, ..
                },
                Some(key),
            ) => format!(" encrypted with {key}"),
            (_, Some(key)) => format!(" with {key}"),
            (_, None) => String::new(),
        };
        self.ran
            .lock()
            .unwrap()
            .push(format!("{} {image} {mountpoint}{keyed}", op.name()));
        if self.refused.lock().unwrap().contains(image) {
            return Err("the loop device is busy".into());
        }
        Ok(match op {
            HelperOp::Create { size_mib, .. } => HelperAnswer {
                device: Some("/dev/loop0".into()),
                loop_device: None,
                mountpoint: Some(mountpoint.to_owned()),
                size_mib: *size_mib,
                created: true,
                snapshot: None,
            },
            // An encrypted image (opened with a key) is mounted from its mapping, on the loop
            // device.
            HelperOp::Open { .. } if keys.current.is_some() => HelperAnswer {
                device: Some("/dev/mapper/ever-res_v".into()),
                loop_device: Some("/dev/loop0".into()),
                mountpoint: Some(mountpoint.to_owned()),
                size_mib: 64,
                created: false,
                snapshot: None,
            },
            HelperOp::Open { .. } | HelperOp::Grow { .. } => HelperAnswer {
                device: Some("/dev/loop0".into()),
                loop_device: None,
                mountpoint: Some(mountpoint.to_owned()),
                size_mib: 64,
                created: false,
                snapshot: None,
            },
            HelperOp::Snapshot { snapshot, .. } => {
                if let Some(why) = self.failing.lock().unwrap().clone() {
                    return Err(why);
                }
                HelperAnswer {
                    size_mib: 64,
                    snapshot: Some(format!("/pool/.snapshots/{snapshot}.img")),
                    created: true,
                    ..HelperAnswer::default()
                }
            }
            HelperOp::Archive { snapshot, .. } => HelperAnswer {
                size_mib: 3,
                snapshot: Some(format!("/pool/.snapshots/{snapshot}.tar.zst")),
                created: true,
                ..HelperAnswer::default()
            },
            HelperOp::Close { .. }
            | HelperOp::Delete { .. }
            | HelperOp::Rekey { .. }
            | HelperOp::Reencrypt { .. }
            | HelperOp::Restore { .. }
            | HelperOp::DeleteSnapshot { .. }
            | HelperOp::DeleteArchive { .. }
            | HelperOp::RestoreArchive { .. }
            | HelperOp::Wipe { .. } => HelperAnswer::default(),
        })
    }

    fn throttles(&self) -> bool {
        self.throttling
    }

    async fn run_throttled(
        &self,
        op: &HelperOp,
        keys: &Keys,
        throttle: &crate::engine::DeviceThrottle,
    ) -> Result<HelperAnswer, String> {
        let (image, mountpoint) = op.paths();
        self.ran.lock().unwrap().push(format!(
            "{} {image} {mountpoint} with {} then {} at {} {:?}/{:?}",
            op.name(),
            keys.current.as_deref().unwrap_or("-"),
            keys.next.as_deref().unwrap_or("-"),
            throttle.device,
            throttle.read_bps,
            throttle.write_bps,
        ));
        let hold = self.hold.lock().unwrap().clone();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        match self.failing.lock().unwrap().clone() {
            Some(why) => Err(why),
            None => Ok(HelperAnswer::default()),
        }
    }
}

/// One's keys, as the link gives them: the key of `res_x` is `key-of-res_x`.
#[derive(Default)]
struct StaticKeys(Mutex<Vec<String>>);

impl StaticKeys {
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[async_trait]
impl KeySource for StaticKeys {
    async fn keys(&self, id: &str) -> Result<Keys, String> {
        self.0.lock().unwrap().push(id.to_owned());
        Ok(Keys {
            current: Some(format!("key-of-{id}")),
            next: None,
        })
    }

    async fn versions(&self, id: &str, from_version: u32, to_version: u32) -> Result<Keys, String> {
        self.0
            .lock()
            .unwrap()
            .push(format!("{id} v{from_version}-v{to_version}"));
        Ok(Keys {
            current: Some(format!("key-of-{id}-v{from_version}")),
            next: Some(format!("key-of-{id}-v{to_version}")),
        })
    }
}

fn ask(id: &str) -> VolumeCreate {
    VolumeCreate {
        id: id.into(),
        name: format!("ever-{id}"),
        driver: NodeDriver::Image,
        pool: None,
        size_mib: 64,
        part: None,
        encrypted: false,
    }
}

const IMAGE: &str = "/var/lib/ever-one/pools/default/ever-res_v.img";
const AT: &str = "/var/lib/ever-one/volumes/res_v";

/// Decision 6 on the node: a new `image` volume is the helper's image, mounted, and the engine
/// volume bound to the mount point, labelled with its id and driver; it is open from then on.
#[tokio::test]
async fn an_image_volume_is_the_helpers_mount_bound_as_an_engine_volume() {
    let engine = FakeEngine::new();
    let helper = Arc::new(FakeHelper::default());
    let driver = ImageDriver::new(helper.clone());
    assert_eq!(paths("res_v"), (IMAGE.to_owned(), AT.to_owned()));

    let made = crate::volumes::ensure(&engine, Some(&driver), &ask("res_v"))
        .await
        .unwrap();
    assert_eq!(helper.ran(), [format!("create {IMAGE} {AT}")]);
    assert!(
        engine
            .take_calls()
            .contains(&format!("create_bound_volume ever-res_v {AT}"))
    );
    assert_eq!(
        (made.driver, made.created, made.mountpoint.as_deref()),
        (NodeDriver::Image, true, Some(AT))
    );
    let held = engine.volumes().await.unwrap();
    assert_eq!(held[0].labels[VOLUME_LABEL], "res_v");
    assert_eq!(held[0].labels[DRIVER_LABEL], "image");
    assert!(driver.is_open("ever-res_v"));

    // Applied again: open already, so the helper is not run.
    crate::volumes::ensure(&engine, Some(&driver), &ask("res_v"))
        .await
        .unwrap();
    assert_eq!(helper.ran(), [] as [String; 0]);

    // The agent restarts (a new driver over the same engine): the next apply opens it.
    let restarted = ImageDriver::new(helper.clone());
    let again = crate::volumes::ensure(&engine, Some(&restarted), &ask("res_v"))
        .await
        .unwrap();
    assert!(!again.created);
    assert_eq!(helper.ran(), [format!("open {IMAGE} {AT}")]);
    assert!(restarted.is_open("ever-res_v"));
}

/// Without a helper an `image` volume is refused, naming what is missing. A `dir` volume of the
/// same name is never taken for one: an unencrypted ask (decision 6's platform default) answers
/// it as the `dir` volume it is, so no data moves, and an encrypted ask is refused.
#[tokio::test]
async fn without_a_helper_or_over_a_dir_volume_an_image_volume_is_refused() {
    let engine = FakeEngine::new();
    let refused = crate::volumes::ensure(&engine, None, &ask("res_v"))
        .await
        .unwrap_err();
    assert!(refused.1.contains("ONE_AGENT_IMAGE"), "{refused:?}");

    let labels = BTreeMap::from([(VOLUME_LABEL.to_owned(), "res_v".to_owned())]);
    engine.create_volume("ever-res_v", &labels).await.unwrap();
    let helper = Arc::new(FakeHelper::default());
    let driver = ImageDriver::new(helper.clone());
    let kept = crate::volumes::ensure(&engine, Some(&driver), &ask("res_v"))
        .await
        .unwrap();
    assert_eq!((kept.driver, kept.created), (NodeDriver::Dir, false));
    let encrypted = VolumeCreate {
        encrypted: true,
        ..ask("res_v")
    };
    let refused = crate::volumes::ensure(&engine, Some(&driver), &encrypted)
        .await
        .unwrap_err();
    assert!(refused.1.contains("`dir` volume"), "{refused:?}");
    assert!(
        helper.ran().is_empty(),
        "the helper never runs over a `dir` volume"
    );
}

/// At the agent's start every `image` volume is opened again; one that cannot be is reported and
/// stays closed; `dir` volumes are left alone.
#[tokio::test]
async fn the_agents_start_reopens_image_volumes_and_reports_those_that_fail() {
    let engine = FakeEngine::new();
    for id in ["res_a", "res_b"] {
        let labels = BTreeMap::from([
            (VOLUME_LABEL.to_owned(), id.to_owned()),
            (DRIVER_LABEL.to_owned(), "image".to_owned()),
        ]);
        engine
            .create_bound_volume(&format!("ever-{id}"), &labels, &paths(id).1)
            .await
            .unwrap();
    }
    let dir = BTreeMap::from([(VOLUME_LABEL.to_owned(), "res_d".to_owned())]);
    engine.create_volume("ever-res_d", &dir).await.unwrap();
    let helper = Arc::new(FakeHelper::default());
    helper.refused.lock().unwrap().insert(paths("res_b").0);
    let driver = ImageDriver::new(helper.clone());

    let failed = driver.reopen(&engine).await;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, "ever-res_b");
    assert!(failed[0].1.contains("busy"));
    assert!(driver.is_open("ever-res_a") && !driver.is_open("ever-res_b"));
    assert!(!driver.is_open("ever-res_d"));
    assert_eq!(helper.ran().len(), 2, "the dir volume is not the helper's");
}

/// A container never starts on an `image` volume this agent has not opened (the engine would bind
/// the empty mount point); once it is open, it starts with the volume mounted.
#[tokio::test]
async fn nothing_starts_on_an_image_volume_that_is_not_open() {
    use ever_one_node_proto::runtime::{NodeState, ProcessSpec, VolumeMountSpec};
    let engine = Arc::new(FakeEngine::new());
    let labels = BTreeMap::from([
        (VOLUME_LABEL.to_owned(), "res_v".to_owned()),
        (DRIVER_LABEL.to_owned(), "image".to_owned()),
    ]);
    engine
        .create_bound_volume("ever-res_v", &labels, AT)
        .await
        .unwrap();
    let helper = Arc::new(FakeHelper::default());
    helper.refused.lock().unwrap().insert(IMAGE.to_owned());
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    assert_eq!(driver.reopen(engine.as_ref()).await.len(), 1);
    let w = crate::workloads::Workloads::new(engine.clone(), None).with_images(driver.clone());

    let p = ProcessSpec {
        volumes: vec![VolumeMountSpec {
            name: "ever-res_v".into(),
            path: "/data".into(),
            ..VolumeMountSpec::default()
        }],
        workspace: "ws_1".into(),
        project: "prj_1".into(),
        environment: "prod".into(),
        resource: "res_a".into(),
        process: "web".into(),
        release: "rel_1".into(),
        image: "ghcr.io/acme/web@sha256:1".into(),
        command: vec![],
        args: vec![],
        env: BTreeMap::default(),
        ports: vec![],
        limits: ever_one_node_proto::runtime::Limits::default(),
        restart: ever_one_node_proto::runtime::Restart::default(),
        user: None,
        template: None,
        spec_hash: None,
        replicas: 1,
        network: ever_one_node_proto::runtime::network_name("prj_1", "prod"),
        aliases: Vec::new(),
        readiness: None,
        liveness: None,
        runtime: None,
        rollout: None,
        stop_grace_s: None,
        depends_on: Vec::new(),
        secret_env: Vec::new(),
        metrics: None,
        files: Vec::new(),
    };
    // The state names the volume as a `dir` one (an older plan): the engine's says `image`.
    let state = |generation: u64| NodeState {
        generation,
        processes: vec![p.clone()],
        volumes: vec![VolumeCreate {
            driver: NodeDriver::Dir,
            ..ask("res_v")
        }],
        ..NodeState::default()
    };
    let refused = w.apply(&state(1)).await.unwrap_err();
    assert!(
        refused.to_string().contains("not open on this server"),
        "{refused}"
    );
    assert!(
        engine.spec(&p.container_name(0)).is_none(),
        "nothing started"
    );

    helper.refused.lock().unwrap().clear();
    assert_eq!(
        driver.reopen(engine.as_ref()).await,
        [] as [(String, String); 0]
    );
    w.apply(&state(2)).await.unwrap();
    let spec = engine.spec(&p.container_name(0)).unwrap();
    assert!(
        spec.mounts
            .iter()
            .any(|m| m.source == "ever-res_v" && m.target == "/data"),
        "{:?}",
        spec.mounts
    );
}

/// `volume.delete` of an `image` volume: the engine volume, then the helper removes the image.
#[tokio::test]
async fn deleting_an_image_volume_removes_the_engine_volume_then_the_image() {
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    let volumes = crate::volumes::Volumes::new(engine.clone(), "/").with_images(driver.clone());
    volumes.create(&ask("res_v")).await.unwrap();
    let _ = helper.ran();
    assert!(volumes.delete("ever-res_v").await.unwrap());
    assert_eq!(helper.ran(), [format!("delete {IMAGE} {AT}")]);
    assert_eq!(
        engine.volumes().await.unwrap(),
        [] as [crate::engine::EngineVolume; 0]
    );
    assert!(!driver.is_open("ever-res_v"));
}

/// The helper's container runs the agent's image privileged, sharing the host's processes, with
/// `/dev` and the image's pool bound; its answer is the last JSON line it printed.
#[tokio::test]
async fn the_helper_container_and_its_answers() {
    let engine = Arc::new(FakeEngine::new());
    engine.answer_one_shots(Arc::new(|spec| OneShotOutput {
        exit_code: 0,
        stdout: format!(
            "noise\n{{\"device\":\"/dev/loop7\",\"mountpoint\":\"{AT}\",\"size_mib\":64,\"created\":true}}\n{}",
            spec.command.len()
        ),
        stderr: String::new(),
    }));
    let helper = InContainer::new(engine.clone(), "registry.ever.test/agent@sha256:1");
    let op = HelperOp::Create {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        size_mib: 64,
        encrypted: false,
    };
    let spec = helper.spec(&op, &Keys::default()).unwrap();
    assert_eq!(spec.image, "registry.ever.test/agent@sha256:1");
    assert_eq!(
        &spec.command[..3],
        ["ever-node", "volume-helper", "--host-ns"]
    );
    let sent: HelperOp = serde_json::from_str(&spec.command[3]).unwrap();
    assert_eq!(sent, op);
    assert_eq!(
        spec.binds,
        [
            "/dev:/dev".to_owned(),
            "/var/lib/ever-one/pools/default:/var/lib/ever-one/pools/default".to_owned(),
            "/run/cryptsetup:/run/cryptsetup".to_owned(),
        ]
    );
    assert!(spec.privileged && spec.host_pid && spec.stdin.is_none());
    let answer = helper.run(&op, &Keys::default()).await.unwrap();
    assert_eq!(answer.device.as_deref(), Some("/dev/loop7"));

    // An encrypted image's keys go on the container's standard input, which nothing shows; never in
    // its command line.
    let keys = Keys {
        current: Some("k-now".into()),
        next: Some("k-next".into()),
    };
    let spec = helper.spec(&op, &keys).unwrap();
    assert_eq!(spec.command[3], "--keys-stdin");
    assert!(
        spec.command
            .iter()
            .all(|a| !a.contains("k-now") && !a.contains("k-next")),
        "{:?}",
        spec.command
    );
    let Some(SecretInput(line)) = &spec.stdin else {
        panic!("no keys on standard input")
    };
    assert_eq!(Keys::from_line(line).unwrap(), keys);
    let shown = format!("{spec:?}");
    assert!(
        !shown.contains("k-now") && shown.contains("<redacted>"),
        "{shown}"
    );
    assert!(!Keys::from_line("k-now").unwrap_err().contains("k-now"));

    assert!(
        read_answer(1, r#"{"error":"a volume only grows"}"#, "")
            .unwrap_err()
            .contains("only grows")
    );
    assert!(
        read_answer(125, "", "docker: no such image\n")
            .unwrap_err()
            .contains("no such image")
    );
    assert!(
        read_answer(1, r#"{"device":"/dev/loop1","size_mib":1}"#, "boom")
            .unwrap_err()
            .contains("exit 1")
    );
}

/// A-H13-1 for `image` volumes on a real engine: the helper's container mounts the image in the
/// host's namespace; a consumer writes through the engine volume; with the image closed the same
/// engine volume shows the empty mount point (the data was in the image, not on the host's disk);
/// opened again, the data is back; deleting removes the image. Runs only where it can: a Linux
/// container with the engine's socket, `EVER_ONE_IMAGE_IT=<helper image>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one story on a real engine: make, write, throttle, grow, snapshot, close, reopen, delete"
)]
async fn image_volumes_on_a_real_engine() {
    let Ok(helper_image) = std::env::var("EVER_ONE_IMAGE_IT") else {
        return;
    };
    let engine: Arc<dyn crate::engine::Engine> = Arc::new(
        crate::engine::docker::DockerEngine::connect(std::path::Path::new("/var/run/docker.sock"))
            .unwrap(),
    );
    let helper = Arc::new(InContainer::new(engine.clone(), helper_image.clone()));
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    let id = format!("res_it{}", ulid::Ulid::new().to_string().to_lowercase());
    let name = format!("ever-{id}");
    let (image, at) = paths(&id);
    let sh = |binds: Vec<String>, script: String| crate::engine::OneShot {
        image: helper_image.clone(),
        command: vec!["sh".into(), "-c".into(), script],
        binds,
        ..crate::engine::OneShot::default()
    };
    let in_volume = |script: &str| sh(vec![format!("{name}:/data")], script.to_owned());

    let made = crate::volumes::ensure(engine.as_ref(), Some(&driver), &ask(&id))
        .await
        .unwrap();
    assert!(made.created && driver.is_open(&name), "{made:?}");
    let wrote = engine
        .run_once(&in_volume(
            "echo kept > /data/marker && df -m /data | tail -1",
        ))
        .await
        .unwrap();
    assert_eq!(wrote.exit_code, 0, "{wrote:?}");
    let read = engine
        .run_once(&in_volume("cat /data/marker"))
        .await
        .unwrap();
    assert_eq!(read.stdout.trim(), "kept", "{read:?}");

    // Decision 11, A-H13-16: IO limits throttle the volume's loop device. 20 MB written at
    // 5 MB/s take about 4 s (within 15 %: 3.4 s at least); unthrottled, far less (the control).
    let device = driver.device(&name).expect("an open volume's device");
    let timed = |throttles: Vec<crate::engine::DeviceThrottle>| {
        let spec = crate::engine::OneShot {
            throttles,
            ..in_volume("dd if=/dev/zero of=/data/io bs=1M count=20 oflag=direct 2>&1 | tail -1")
        };
        let engine = engine.clone();
        async move {
            let started = std::time::Instant::now();
            let out = engine.run_once(&spec).await.unwrap();
            assert_eq!(out.exit_code, 0, "{out:?}");
            started.elapsed().as_secs_f64()
        }
    };
    let free = timed(Vec::new()).await;
    let throttled = timed(vec![crate::engine::DeviceThrottle {
        device: device.clone(),
        write_bps: Some(5_000_000),
        ..crate::engine::DeviceThrottle::default()
    }])
    .await;
    assert!(
        throttled >= 3.4 && throttled - free >= 2.5,
        "throttled {throttled:.1} s, free {free:.1} s on {device}"
    );

    // Grown online (decision 24): the data stays, the filesystem is bigger while it is mounted.
    let grown = helper
        .run(
            &HelperOp::Grow {
                image: image.clone(),
                mountpoint: at.clone(),
                size_mib: 128,
            },
            &Keys::default(),
        )
        .await
        .unwrap();
    assert_eq!(grown.size_mib, 128);
    let bigger = engine
        .run_once(&in_volume("cat /data/marker; df -m /data | tail -1"))
        .await
        .unwrap();
    let mut bigger_lines = bigger.stdout.lines();
    assert_eq!(
        bigger_lines.next().map(str::trim),
        Some("kept"),
        "{bigger:?}"
    );
    let size_mb: u64 = bigger_lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|n| n.parse().ok())
        .unwrap_or_default();
    assert!(size_mb > 100, "grown online: {bigger:?}");

    // A native snapshot (decision 25) where the pool copies by reference, refused in words
    // otherwise; either way the mounted filesystem is frozen for the copy and thawed after (a
    // write goes through).
    let snapshot = |op: &str| -> HelperOp {
        serde_json::from_value(serde_json::json!({
            "op": op, "image": image, "mountpoint": at, "snapshot": "snap_it",
        }))
        .unwrap()
    };
    match helper.run(&snapshot("snapshot"), &Keys::default()).await {
        Ok(taken) => {
            assert!(taken.created && taken.snapshot.is_some(), "{taken:?}");
            // Restored into the same volume (decision 26): what was written since is gone, what
            // was there stays.
            let later = engine
                .run_once(&in_volume("echo later > /data/later"))
                .await
                .unwrap();
            assert_eq!(later.exit_code, 0, "{later:?}");
            helper
                .run(&snapshot("restore"), &Keys::default())
                .await
                .unwrap();
            helper
                .run(
                    &HelperOp::Open {
                        image: image.clone(),
                        mountpoint: at.clone(),
                    },
                    &Keys::default(),
                )
                .await
                .unwrap();
            let back = engine
                .run_once(&in_volume(
                    "test -e /data/later && echo there || echo gone; cat /data/marker",
                ))
                .await
                .unwrap();
            let lines: Vec<&str> = back.stdout.lines().map(str::trim).collect();
            assert_eq!(lines, ["gone", "kept"], "{back:?}");
            helper
                .run(&snapshot("delete_snapshot"), &Keys::default())
                .await
                .unwrap();
        }
        Err(why) => assert!(why.contains(crate::volume_helper::NO_REFLINK), "{why}"),
    }
    let thawed = engine
        .run_once(&in_volume("echo after > /data/after && cat /data/after"))
        .await
        .unwrap();
    assert_eq!(thawed.stdout.trim(), "after", "{thawed:?}");

    // An archive of the open volume's tree, packed by the helper's container through
    // the host's `/proc/1/root`: it unpacks to what the consumer wrote. A snapshot delete removes
    // it.
    let pool = super::IMAGE_POOL_DIR;
    let archived = helper
        .run(
            &HelperOp::Archive {
                pool: pool.to_owned(),
                name: name.clone(),
                source: at.clone(),
                mounted: true,
                snapshot: "snap_ar".into(),
            },
            &Keys::default(),
        )
        .await
        .unwrap();
    let file = archived.snapshot.clone().unwrap_or_default();
    assert!(
        archived.created && file.ends_with("/snap_ar.tar.zst"),
        "{archived:?}"
    );
    let encoded = engine
        .run_once(&sh(
            vec![format!("{pool}:{pool}:ro")],
            format!("base64 -w0 {file}"),
        ))
        .await
        .unwrap();
    assert_eq!(encoded.exit_code, 0, "{encoded:?}");
    let bytes = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        encoded.stdout.trim(),
    )
    .unwrap();
    let unpacked = std::env::temp_dir().join(format!("ever-one-archive-it-{id}"));
    std::fs::create_dir_all(&unpacked).unwrap();
    let manifest = crate::volume_archive::unpack(bytes.as_slice(), None, &unpacked).unwrap();
    assert_eq!(
        std::fs::read_to_string(unpacked.join("marker")).unwrap(),
        "kept\n",
        "{manifest:?}"
    );
    let _ = std::fs::remove_dir_all(&unpacked);

    // A restore from it: what the consumer changed since is replaced by the
    // archive's tree, which the helper's container writes through the host's `/proc/1/root`.
    let changed = engine
        .run_once(&in_volume(
            "echo changed > /data/marker && echo new > /data/extra",
        ))
        .await
        .unwrap();
    assert_eq!(changed.exit_code, 0, "{changed:?}");
    helper
        .run(
            &HelperOp::RestoreArchive {
                pool: pool.to_owned(),
                name: name.clone(),
                into: at.clone(),
                mounted: true,
                snapshot: "snap_ar".into(),
            },
            &Keys::default(),
        )
        .await
        .unwrap();
    let restored = engine
        .run_once(&in_volume(
            "cat /data/marker; test -e /data/extra && echo extra || echo no-extra",
        ))
        .await
        .unwrap();
    assert_eq!(
        restored.stdout.lines().collect::<Vec<_>>(),
        ["kept", "no-extra"],
        "{restored:?}"
    );
    helper
        .run(
            &HelperOp::DeleteSnapshot {
                image: image.clone(),
                mountpoint: at.clone(),
                snapshot: "snap_ar".into(),
            },
            &Keys::default(),
        )
        .await
        .unwrap();
    let gone = engine
        .run_once(&sh(
            vec![format!("{pool}:{pool}:ro")],
            format!("test -e {file} && echo there || echo gone"),
        ))
        .await
        .unwrap();
    assert_eq!(gone.stdout.trim(), "gone", "{gone:?}");

    // Closed: the engine volume shows the bare mount point; the data was in the image.
    helper
        .run(
            &HelperOp::Close {
                image: image.clone(),
                mountpoint: at.clone(),
            },
            &Keys::default(),
        )
        .await
        .unwrap();
    let bare = engine
        .run_once(&in_volume("cat /data/marker 2>/dev/null || echo absent"))
        .await
        .unwrap();
    assert_eq!(bare.stdout.trim(), "absent", "{bare:?}");

    // The agent's start opens it again: the data is back. (Other `image` volumes on this engine,
    // another test's, are not this test's to judge.)
    let restarted = ImageDriver::new(helper.clone());
    let failed = restarted.reopen(engine.as_ref()).await;
    assert!(failed.iter().all(|(n, _)| n != &name), "{failed:?}");
    assert!(restarted.is_open(&name));
    let back = engine
        .run_once(&in_volume("cat /data/marker"))
        .await
        .unwrap();
    assert_eq!(back.stdout.trim(), "kept", "{back:?}");

    let volumes = crate::volumes::Volumes::new(engine.clone(), "/").with_images(driver.clone());
    assert!(volumes.delete(&name).await.unwrap());
    let pool = super::IMAGE_POOL_DIR;
    let gone = engine
        .run_once(&sh(
            vec![format!("{pool}:{pool}")],
            format!("test -e {image} && echo there || echo gone"),
        ))
        .await
        .unwrap();
    assert_eq!(gone.stdout.trim(), "gone", "{gone:?}");
}

/// A-H13-4 and A-H13-5 on a real engine, with the helper image `EVER_ONE_IMAGE_IT`
/// names (CI's `node-sandbox` job: the node image it builds). An encrypted volume is LUKS2 under
/// its filesystem: what a consumer writes is not in the image file in the clear; closed, it opens
/// only with its key; a rekey leaves the old key unable to open it; an online re-encryption and
/// an online grow keep the data; IO limits throttle its mapping; delete removes the image.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one story on a real engine: make, write, throttle, close, reopen, rotate, re-encrypt, grow, delete"
)]
async fn encrypted_image_volumes_on_a_real_engine() {
    let Ok(helper_image) = std::env::var("EVER_ONE_IMAGE_IT") else {
        return;
    };
    let engine: Arc<dyn crate::engine::Engine> = Arc::new(
        crate::engine::docker::DockerEngine::connect(std::path::Path::new("/var/run/docker.sock"))
            .unwrap(),
    );
    let helper = Arc::new(InContainer::new(engine.clone(), helper_image.clone()));
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    let source = Arc::new(StaticKeys::default());
    driver.set_key_source(source.clone());
    let id = format!("res_it{}", ulid::Ulid::new().to_string().to_lowercase());
    let name = format!("ever-{id}");
    let (image, at) = paths(&id);
    let pool = super::IMAGE_POOL_DIR;
    let sh = |binds: Vec<String>, script: String| crate::engine::OneShot {
        image: helper_image.clone(),
        command: vec!["sh".into(), "-c".into(), script],
        binds,
        ..crate::engine::OneShot::default()
    };
    let in_volume = |script: &str| sh(vec![format!("{name}:/data")], script.to_owned());
    let in_pool = |script: String| sh(vec![format!("{pool}:{pool}")], script);
    let key = |k: &str| Keys {
        current: Some(k.to_owned()),
        next: None,
    };
    let op = |op: &str| -> HelperOp {
        serde_json::from_value(serde_json::json!({ "op": op, "image": image, "mountpoint": at }))
            .unwrap()
    };
    let marker = format!("plaintext-{}", ulid::Ulid::new());

    let made = crate::volumes::ensure(
        engine.as_ref(),
        Some(&driver),
        &VolumeCreate {
            encrypted: true,
            ..ask(&id)
        },
    )
    .await
    .unwrap();
    assert!(made.created && driver.is_open(&name), "{made:?}");
    let device = driver.device(&name).expect("an open volume's device");
    assert_eq!(device, format!("/dev/mapper/{name}"));
    let wrote = engine
        .run_once(&in_volume(&format!(
            "for i in $(seq 1 200); do echo {marker}; done > /data/marker && sync && head -1 /data/marker"
        )))
        .await
        .unwrap();
    assert_eq!(wrote.stdout.trim(), marker, "{wrote:?}");

    // IO limits throttle the mapping: 20 MB at 5 MB/s take about 4 s.
    let timed = |throttles: Vec<crate::engine::DeviceThrottle>| {
        let spec = crate::engine::OneShot {
            throttles,
            ..in_volume("dd if=/dev/zero of=/data/io bs=1M count=20 oflag=direct 2>&1 | tail -1")
        };
        let engine = engine.clone();
        async move {
            let started = std::time::Instant::now();
            let out = engine.run_once(&spec).await.unwrap();
            assert_eq!(out.exit_code, 0, "{out:?}");
            started.elapsed().as_secs_f64()
        }
    };
    let free = timed(Vec::new()).await;
    let throttled = timed(vec![crate::engine::DeviceThrottle {
        device: device.clone(),
        write_bps: Some(5_000_000),
        ..crate::engine::DeviceThrottle::default()
    }])
    .await;
    assert!(
        throttled >= 3.4 && throttled - free >= 2.5,
        "throttled {throttled:.1} s, free {free:.1} s on {device}"
    );

    // Closed: the image is LUKS2, and the marker is nowhere in it in the clear.
    helper.run(&op("close"), &Keys::default()).await.unwrap();
    let at_rest = engine
        .run_once(&in_pool(format!(
            "cryptsetup luksDump {image} | grep -E '^Version:'; grep -c {marker} {image} || true"
        )))
        .await
        .unwrap();
    let lines: Vec<&str> = at_rest.stdout.lines().map(str::trim).collect();
    assert_eq!(lines.len(), 2, "{at_rest:?}");
    assert!(lines[0].ends_with('2'), "LUKS2: {at_rest:?}");
    assert_eq!(lines[1], "0", "no plaintext in the image: {at_rest:?}");

    // At the agent's start without One the volume stays closed; with the key it opens.
    let restarted = ImageDriver::new(helper.clone());
    let failed = restarted.reopen(engine.as_ref()).await;
    assert!(
        failed.iter().any(|(n, why)| n == &name && needs_key(why)),
        "{failed:?}"
    );
    let wrong = helper
        .run(&op("open"), &key("not-the-key"))
        .await
        .unwrap_err();
    assert!(wrong.contains("No key available"), "{wrong}");
    restarted.set_key_source(source.clone());
    let failed = restarted.reopen(engine.as_ref()).await;
    assert!(failed.iter().all(|(n, _)| n != &name), "{failed:?}");
    let back = engine
        .run_once(&in_volume("head -1 /data/marker"))
        .await
        .unwrap();
    assert_eq!(back.stdout.trim(), marker, "{back:?}");

    // A rekey, online: afterwards only the next key opens it.
    let first = format!("key-of-{id}");
    let rotated = |current: &str, next: &str| Keys {
        current: Some(current.to_owned()),
        next: Some(next.to_owned()),
    };
    helper
        .run(&op("rekey"), &rotated(&first, "second-key"))
        .await
        .unwrap();
    helper.run(&op("close"), &Keys::default()).await.unwrap();
    let old = helper.run(&op("open"), &key(&first)).await.unwrap_err();
    assert!(old.contains("No key available"), "{old}");
    helper.run(&op("open"), &key("second-key")).await.unwrap();

    // An online re-encryption, then a grow: the data stays, the filesystem is bigger.
    helper
        .run(&op("reencrypt"), &rotated("second-key", "third-key"))
        .await
        .unwrap();
    // The filesystem's size in MB as `df` puts it (the mapping less ext4's own: the LUKS2 header
    // takes 16 MiB of the image, so a 64 MiB image holds about 43 MB and a 128 MiB one about 100).
    let df_mb = |stdout: &str| -> u64 {
        stdout
            .lines()
            .last()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse().ok())
            .unwrap_or_default()
    };
    let before = engine
        .run_once(&in_volume("df -m /data | tail -1"))
        .await
        .unwrap();
    let before_mb = df_mb(&before.stdout);
    assert!(before_mb > 0, "{before:?}");
    let grow: HelperOp = serde_json::from_value(
        serde_json::json!({ "op": "grow", "image": image, "mountpoint": at, "size_mib": 128 }),
    )
    .unwrap();
    let grown = helper.run(&grow, &key("third-key")).await.unwrap();
    assert_eq!(grown.size_mib, 128);
    let after = engine
        .run_once(&in_volume("head -1 /data/marker; df -m /data | tail -1"))
        .await
        .unwrap();
    assert_eq!(
        after.stdout.lines().next().map(str::trim),
        Some(marker.as_str()),
        "{after:?}"
    );
    // 64 MiB more image is 64 MiB more mapping: most of it shows (CI saw 43 → 100).
    let after_mb = df_mb(&after.stdout);
    assert!(
        after_mb >= before_mb + 40,
        "grown online from {before_mb} MB: {after:?}"
    );

    let volumes = crate::volumes::Volumes::new(engine.clone(), "/").with_images(driver.clone());
    assert!(volumes.delete(&name).await.unwrap());
    let gone = engine
        .run_once(&in_pool(format!(
            "test -e {image} && echo there || echo gone"
        )))
        .await
        .unwrap();
    assert_eq!(gone.stdout.trim(), "gone", "{gone:?}");
}

/// Decision 19 on the node: an encrypted `image` volume is made and opened with its key from One
/// (the key source, the link) and labelled so. Without One the key is missing: nothing is made,
/// and at the agent's start the volume stays closed ([`NEEDS_KEY`]) until the key comes. Its
/// encryption never changes, and a `dir` volume is never encrypted.
#[tokio::test]
async fn an_encrypted_image_volume_takes_its_key_from_one() {
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    let volumes = crate::volumes::Volumes::new(engine.clone(), "/").with_images(driver.clone());
    let secret = VolumeCreate {
        encrypted: true,
        ..ask("res_v")
    };

    let refused = volumes.create(&secret).await.unwrap_err();
    assert!(refused.1.contains(NEEDS_KEY), "{refused:?}");
    assert!(helper.ran().is_empty() && engine.volumes().await.unwrap().is_empty());

    let source = Arc::new(StaticKeys::default());
    driver.set_key_source(source.clone());
    volumes.create(&secret).await.unwrap();
    assert_eq!(
        helper.ran(),
        [format!("create {IMAGE} {AT} encrypted with key-of-res_v")]
    );
    assert_eq!(source.asked(), ["res_v"]);
    let held = engine.volumes().await.unwrap();
    assert!(is_encrypted(&held[0]), "{:?}", held[0].labels);

    let changed = volumes.create(&ask("res_v")).await.unwrap_err();
    assert!(changed.1.contains("does not change"), "{changed:?}");
    let dir = volumes
        .create(&VolumeCreate {
            driver: NodeDriver::Dir,
            ..secret.clone()
        })
        .await
        .unwrap_err();
    assert!(dir.1.contains("only an `image` volume"), "{dir:?}");

    // The agent restarts before the link is up: the volume stays closed, and nothing starts on it;
    // once One gives the key, it opens.
    let restarted = ImageDriver::new(helper.clone());
    let failed = restarted.reopen(engine.as_ref()).await;
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(needs_key(&failed[0].1), "{failed:?}");
    assert!(!restarted.is_open("ever-res_v") && helper.ran().is_empty());
    restarted.set_key_source(source.clone());
    assert_eq!(
        restarted.reopen(engine.as_ref()).await,
        [] as [(String, String); 0]
    );
    assert_eq!(
        helper.ran(),
        [format!("open {IMAGE} {AT} with key-of-res_v")]
    );
    assert!(restarted.is_open("ever-res_v"));
}

/// Decision 20 / A-H13-4 on the node: after a start without its key an encrypted volume is
/// `locked` (so `volume.list` and `volume.inspect` say), and the agent's unlock pass opens it once
/// One gives the key; the pass touches neither a plain volume nor one already open.
#[tokio::test]
async fn a_locked_volume_says_so_and_unlocks_when_its_key_comes() {
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let source = Arc::new(StaticKeys::default());
    let first = Arc::new(ImageDriver::new(helper.clone()));
    first.set_key_source(source.clone());
    let made = crate::volumes::Volumes::new(engine.clone(), "/").with_images(first.clone());
    let secret = VolumeCreate {
        encrypted: true,
        ..ask("res_v")
    };
    let on = made.create(&secret).await.unwrap();
    assert!(on.encrypted && !on.locked, "{on:?}");
    made.create(&ask("res_p")).await.unwrap();
    let _ = (helper.ran(), source.asked());

    // The agent restarts with the link down: the plain volume opens, the encrypted one does not.
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    let volumes = crate::volumes::Volumes::new(engine.clone(), "/").with_images(driver.clone());
    let failed = driver.reopen(engine.as_ref()).await;
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "ever-res_v");
    let listed = volumes.list().await.unwrap();
    let locked: Vec<_> = listed
        .iter()
        .map(|v| (v.name.as_str(), v.encrypted, v.locked))
        .collect();
    assert_eq!(
        locked,
        [("ever-res_p", false, false), ("ever-res_v", true, true)]
    );
    assert!(volumes.inspect("ever-res_v").await.unwrap().locked);
    let _ = helper.ran();

    // Still no key: the pass tries the locked volume only, and it stays locked.
    let still = driver.unlock(engine.as_ref()).await;
    assert!(needs_key(&still[0].1), "{still:?}");
    assert!(
        helper.ran().is_empty(),
        "the helper is not run without a key"
    );

    // The link is up: the next pass opens it, with its key, and the one after does nothing.
    driver.set_key_source(source.clone());
    assert_eq!(
        driver.unlock(engine.as_ref()).await,
        [] as [(String, String); 0]
    );
    assert_eq!(
        helper.ran(),
        [format!("open {IMAGE} {AT} with key-of-res_v")]
    );
    assert!(!volumes.inspect("ever-res_v").await.unwrap().locked);
    assert_eq!(
        driver.unlock(engine.as_ref()).await,
        [] as [(String, String); 0]
    );
    assert!(helper.ran().is_empty() && source.asked() == ["res_v"]);
}

/// One over the link: `secret.value` answered by `ref` (a key, or a refusal's code; nothing is a
/// timeout), with what it was asked.
#[derive(Default)]
struct FakeOne {
    answers: Mutex<BTreeMap<String, Result<String, Option<String>>>>,
    asked: Mutex<Vec<serde_json::Value>>,
}

impl FakeOne {
    fn answer(&self, version: &str, answer: Result<&str, Option<&str>>) {
        self.answers.lock().unwrap().insert(
            version.to_owned(),
            answer.map(str::to_owned).map_err(|c| c.map(str::to_owned)),
        );
    }
}

#[async_trait]
impl Asker for FakeOne {
    async fn ask(
        &self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, AskError> {
        assert_eq!(kind, ever_one_node_proto::runtime::SECRET_VALUE);
        let version = payload["ref"].as_str().unwrap_or_default().to_owned();
        self.asked.lock().unwrap().push(payload);
        match self.answers.lock().unwrap().get(&version).cloned() {
            Some(Ok(key)) => Ok(serde_json::json!({ "value": key })),
            Some(Err(Some(code))) => Err(AskError::Refused {
                code,
                message: "refused".into(),
            }),
            Some(Err(None)) | None => Err(AskError::Timeout),
        }
    }
}

/// The link's key source asks `secret.value` (kind `volume_key`, the volume's id, no process or
/// release) for the current key, then for a rotation's next one; no rotation under way
/// (`not_found`, or `invalid` from an older One) is no next key; a key One does not give is
/// [`NEEDS_KEY`], so the volume stays `locked`.
#[tokio::test]
async fn the_link_gives_the_current_key_and_a_rotations_next() {
    let one = Arc::new(FakeOne::default());
    let source = LinkKeys(one.clone());
    one.answer("", Ok("k1"));
    one.answer("next", Ok("k2"));
    let keys = source.keys("res_v").await.unwrap();
    assert_eq!(
        (keys.current.as_deref(), keys.next.as_deref()),
        (Some("k1"), Some("k2"))
    );
    let asked = std::mem::take(&mut *one.asked.lock().unwrap());
    assert_eq!(
        asked,
        [
            serde_json::json!({
                "workspace": "", "resource": "res_v", "process": "",
                "secret": "res_v", "ref": "", "kind": "volume_key",
            }),
            serde_json::json!({
                "workspace": "", "resource": "res_v", "process": "",
                "secret": "res_v", "ref": "next", "kind": "volume_key",
            }),
        ]
    );

    for code in ["not_found", "invalid"] {
        one.answer("next", Err(Some(code)));
        let keys = source.keys("res_v").await.unwrap();
        assert_eq!((keys.current.as_deref(), keys.next), (Some("k1"), None));
    }
    one.answer("next", Err(Some("failed")));
    let failed = source.keys("res_v").await.unwrap_err();
    assert!(needs_key(&failed), "{failed}");
    one.answer("", Err(None));
    let unreachable = source.keys("res_v").await.unwrap_err();
    assert!(
        needs_key(&unreachable) && unreachable.contains("in time"),
        "{unreachable}"
    );
    assert!(!unreachable.contains("k1") && !failed.contains("k1"));

    // A rotation's two keys, by version (`ref` is the version's number).
    one.answer("1", Ok("v1"));
    one.answer("2", Ok("v2"));
    one.asked.lock().unwrap().clear();
    let both = source.versions("res_v", 1, 2).await.unwrap();
    assert_eq!(
        (both.current.as_deref(), both.next.as_deref()),
        (Some("v1"), Some("v2"))
    );
    let refs: Vec<_> = one
        .asked
        .lock()
        .unwrap()
        .iter()
        .map(|a| a["ref"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(refs, ["1", "2"]);
    let missing = source.versions("res_v", 1, 3).await.unwrap_err();
    assert!(missing.contains("key version 3"), "{missing}");
}

/// An encrypted volume `res_v` and a plain one `res_p` on `engine`, through a driver over `helper`
/// with One's keys.
async fn encrypted_and_plain(
    engine: &Arc<FakeEngine>,
    helper: &Arc<FakeHelper>,
) -> (Arc<ImageDriver>, Arc<StaticKeys>) {
    let driver = Arc::new(ImageDriver::new(helper.clone()));
    let source = Arc::new(StaticKeys::default());
    driver.set_key_source(source.clone());
    let volumes = crate::volumes::Volumes::new(engine.clone(), "/").with_images(driver.clone());
    volumes
        .create(&VolumeCreate {
            encrypted: true,
            ..ask("res_v")
        })
        .await
        .unwrap();
    volumes.create(&ask("res_p")).await.unwrap();
    let _ = (helper.ran(), source.asked());
    (driver, source)
}

fn rotate(name: &str, to_version: u32, rate_mibps: Option<u32>) -> VolumeRotate {
    VolumeRotate {
        name: name.into(),
        from_version: to_version - 1,
        to_version,
        rate_mibps,
    }
}

/// Decision 21 on the node: `volume.rekey` replaces an encrypted volume's key slot with both keys
/// leased by version, and is refused for a plain volume and one the engine does not hold.
#[tokio::test]
async fn a_rekey_replaces_the_key_slot_with_both_versions() {
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let (driver, source) = encrypted_and_plain(&engine, &helper).await;

    let done = driver
        .rekey(engine.as_ref(), &rotate("ever-res_v", 2, None))
        .await
        .unwrap();
    assert_eq!((done.to_version, done.state), (2, RotationState::Done));
    assert_eq!(source.asked(), ["res_v v1-v2"]);
    assert_eq!(
        helper.ran(),
        [format!("rekey {IMAGE} {AT} with key-of-res_v-v1")]
    );

    let plain = driver
        .rekey(engine.as_ref(), &rotate("ever-res_p", 2, None))
        .await
        .unwrap_err();
    assert_eq!(plain.0, "invalid", "{plain:?}");
    let missing = driver
        .rekey(engine.as_ref(), &rotate("ever-res_x", 2, None))
        .await
        .unwrap_err();
    assert_eq!(missing.0, "not_found", "{missing:?}");
    assert!(helper.ran().is_empty() && source.asked().is_empty());
}

/// A re-encryption opens the volume (either key opens it), then runs in the background in the
/// helper's container with the volume's loop device throttled to its rate (50 MiB/s by default);
/// asked again it answers `running`, then `done`; another version's ask meanwhile is refused; a
/// failure is said once, and the ask after it starts again.
#[tokio::test]
async fn a_reencryption_runs_throttled_in_the_background_and_is_asked_again() {
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper {
        throttling: true,
        ..FakeHelper::default()
    });
    let (driver, source) = encrypted_and_plain(&engine, &helper).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *helper.hold.lock().unwrap() = Some(hold.clone());

    let ask = rotate("ever-res_v", 2, None);
    let started = driver.reencrypt(engine.as_ref(), &ask).await.unwrap();
    assert_eq!(started.state, RotationState::Running);
    let again = driver.reencrypt(engine.as_ref(), &ask).await.unwrap();
    assert_eq!(again.state, RotationState::Running);
    let other = driver
        .reencrypt(engine.as_ref(), &rotate("ever-res_v", 3, None))
        .await
        .unwrap_err();
    assert_eq!(other.0, "conflict", "{other:?}");
    assert_eq!(source.asked(), ["res_v v1-v2"], "asked again: no new lease");
    let fifty = 50 * 1024 * 1024;
    let ran = wait_for_runs(&helper, 2).await;
    assert_eq!(
        ran,
        [
            format!("open {IMAGE} {AT} with key-of-res_v-v1"),
            format!(
                "reencrypt {IMAGE} {AT} with key-of-res_v-v1 then key-of-res_v-v2 at /dev/loop0 Some({fifty})/Some({fifty})"
            ),
        ]
    );
    assert!(driver.is_open("ever-res_v"));

    hold.notify_one();
    assert_eq!(
        settle(&driver, &engine, &ask).await,
        Ok(RotationState::Done)
    );
    assert_eq!(
        driver.reencrypt(engine.as_ref(), &ask).await.unwrap().state,
        RotationState::Done,
        "done stays done"
    );

    // The next rotation fails on the node: said once, then started again on the next ask.
    *helper.hold.lock().unwrap() = None;
    *helper.failing.lock().unwrap() = Some("the device is gone".into());
    let next = rotate("ever-res_v", 3, Some(8));
    driver.reencrypt(engine.as_ref(), &next).await.unwrap();
    let failed = settle(&driver, &engine, &next).await.unwrap_err();
    assert!(failed.contains("the device is gone"), "{failed}");
    let ran = helper.ran();
    let eight = 8 * 1024 * 1024;
    assert!(
        ran.iter()
            .any(|r| r.ends_with(&format!("Some({eight})/Some({eight})"))),
        "{ran:?}"
    );
    *helper.failing.lock().unwrap() = None;
    assert_eq!(
        driver
            .reencrypt(engine.as_ref(), &next)
            .await
            .unwrap()
            .state,
        RotationState::Running,
        "started again"
    );
    assert_eq!(
        settle(&driver, &engine, &next).await,
        Ok(RotationState::Done)
    );

    // A plain volume has nothing to re-encrypt.
    let plain = driver
        .reencrypt(engine.as_ref(), &rotate("ever-res_p", 2, None))
        .await
        .unwrap_err();
    assert_eq!(plain.0, "invalid", "{plain:?}");
}

/// The helper in the agent's own process cannot throttle a re-encryption, so it refuses one, with
/// the reason, before it opens or leases anything; a rekey still runs.
#[tokio::test]
async fn an_in_process_helper_refuses_a_reencryption_but_rekeys() {
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let (driver, source) = encrypted_and_plain(&engine, &helper).await;
    let refused = driver
        .reencrypt(engine.as_ref(), &rotate("ever-res_v", 2, None))
        .await
        .unwrap_err();
    assert_eq!(refused, ("unsupported", NOT_THROTTLED.to_owned()));
    assert!(helper.ran().is_empty() && source.asked().is_empty());
    driver
        .rekey(engine.as_ref(), &rotate("ever-res_v", 2, None))
        .await
        .unwrap();
}

/// Decision 25 on the node: an `image` volume's native snapshot is the helper's copy of its file
/// (no key needed: the copy is of the image as it is on disk); where the pool cannot copy by
/// reference it is an archive of the open volume's tree under its current key, and a `dir`
/// volume's is an archive of the engine's directory; deleting one asks for the
/// archive's removal.
#[tokio::test]
async fn an_image_volumes_snapshot_is_the_helpers_copy() {
    use ever_one_node_proto::volume::NodeSnapshotKind;
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let (driver, _source) = encrypted_and_plain(&engine, &helper).await;
    let ask = |name: &str| ever_one_node_proto::volume::VolumeSnapshotAsk {
        name: name.into(),
        snapshot: "snap_1".into(),
        kind: NodeSnapshotKind::default(),
    };
    let taken = driver
        .snapshot(engine.as_ref(), &ask("ever-res_v"))
        .await
        .unwrap();
    assert_eq!(
        (
            taken.location_ref.as_str(),
            taken.size_bytes,
            taken.created,
            taken.kind
        ),
        (
            "/pool/.snapshots/snap_1.img",
            Some(64 * 1024 * 1024),
            true,
            NodeSnapshotKind::Native
        )
    );
    assert_eq!(helper.ran(), [format!("snapshot {IMAGE} {AT}")]);
    driver
        .delete_snapshot(engine.as_ref(), &ask("ever-res_v"))
        .await
        .unwrap();
    assert_eq!(helper.ran(), [format!("delete_snapshot {IMAGE} {AT}")]);

    *helper.failing.lock().unwrap() = Some(format!(
        "the pool of `{IMAGE}` {}, so …",
        crate::volume_helper::NO_REFLINK
    ));
    let archived = driver
        .snapshot(engine.as_ref(), &ask("ever-res_v"))
        .await
        .unwrap();
    assert_eq!(
        (archived.location_ref.as_str(), archived.kind),
        ("/pool/.snapshots/snap_1.tar.zst", NodeSnapshotKind::Archive)
    );
    let pool = super::IMAGE_POOL_DIR;
    assert_eq!(
        helper.ran(),
        [
            format!("snapshot {IMAGE} {AT}"),
            format!("archive {pool} {AT} with key-of-res_v"),
        ]
    );
    *helper.failing.lock().unwrap() = None;

    let dir = crate::volumes::Volumes::new(engine.clone(), "/");
    dir.create(&VolumeCreate {
        driver: NodeDriver::Dir,
        ..ask_volume("res_d")
    })
    .await
    .unwrap();
    let archived = driver
        .snapshot(engine.as_ref(), &ask("ever-res_d"))
        .await
        .unwrap();
    assert_eq!(archived.kind, NodeSnapshotKind::Archive);
    let data = format!("{}/volumes/ever-res_d/_data", crate::engine::FAKE_DATA_ROOT);
    assert_eq!(helper.ran(), [format!("archive {pool} {data}")]);
    driver
        .delete_snapshot(engine.as_ref(), &ask("ever-res_d"))
        .await
        .unwrap();
    assert_eq!(helper.ran(), [format!("delete_archive {pool} {pool}")]);

    // Its archive restores into the engine's directory; a copy it never has.
    let archive = ever_one_node_proto::volume::VolumeSnapshotAsk {
        kind: NodeSnapshotKind::Archive,
        ..ask("ever-res_d")
    };
    driver.restore(engine.as_ref(), &archive).await.unwrap();
    assert_eq!(helper.ran(), [format!("restore_archive {pool} {data}")]);
    let copy = driver
        .restore(engine.as_ref(), &ask("ever-res_d"))
        .await
        .unwrap_err();
    assert_eq!(copy.0, "unsupported", "{copy:?}");
    assert_eq!(helper.ran(), [] as [String; 0]);
}

/// Decision 26 on the node: a restore is refused while a running container mounts the volume,
/// naming it; once its consumers are stopped, the helper puts the snapshot in place and the
/// volume is opened again with its key.
#[tokio::test]
async fn a_restore_waits_for_the_consumers_to_stop_and_opens_the_volume_again() {
    use ever_one_node_proto::runtime::{NodeState, VolumeMountSpec};
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let (driver, _source) = encrypted_and_plain(&engine, &helper).await;
    let w = crate::workloads::Workloads::new(engine.clone(), None)
        .with_drain(std::time::Duration::ZERO)
        .with_images(driver.clone());
    let p = web(vec![VolumeMountSpec {
        name: "ever-res_v".into(),
        path: "/data".into(),
        ..VolumeMountSpec::default()
    }]);
    let volume = VolumeCreate {
        encrypted: true,
        ..ask("res_v")
    };
    let state = |generation: u64, processes: Vec<_>| NodeState {
        generation,
        processes,
        volumes: vec![volume.clone()],
        ..NodeState::default()
    };
    w.apply(&state(1, vec![p.clone()])).await.unwrap();
    let ask = ever_one_node_proto::volume::VolumeSnapshotAsk {
        name: "ever-res_v".into(),
        snapshot: "snap_1".into(),
        kind: ever_one_node_proto::volume::NodeSnapshotKind::Native,
    };
    let _ = helper.ran();
    let busy = driver.restore(engine.as_ref(), &ask).await.unwrap_err();
    assert_eq!(busy.0, "conflict", "{busy:?}");
    assert!(busy.1.contains(&p.container_name(0)), "{busy:?}");
    assert!(
        helper.ran().is_empty(),
        "nothing is touched while it is mounted"
    );

    w.apply(&state(2, vec![])).await.unwrap();
    let restored = driver.restore(engine.as_ref(), &ask).await.unwrap();
    assert!(restored.encrypted, "{restored:?}");
    assert_eq!(
        helper.ran(),
        [
            format!("restore {IMAGE} {AT}"),
            format!("open {IMAGE} {AT} with key-of-res_v"),
        ]
    );
    assert!(driver.is_open("ever-res_v"));

    // From an archive: the volume open, its tree replaced under its current key.
    let archive = ever_one_node_proto::volume::VolumeSnapshotAsk {
        kind: ever_one_node_proto::volume::NodeSnapshotKind::Archive,
        ..ask
    };
    driver.restore(engine.as_ref(), &archive).await.unwrap();
    let pool = super::IMAGE_POOL_DIR;
    assert_eq!(
        helper.ran(),
        [
            format!("open {IMAGE} {AT} with key-of-res_v"),
            format!("restore_archive {pool} {AT} with key-of-res_v"),
        ]
    );
    assert!(driver.is_open("ever-res_v"));
}

/// Decision 27 on the node: a wipe is refused while a running container mounts the
/// volume; once its consumers are stopped, an `image` volume is opened with its key and its
/// filesystem emptied, and a `dir` volume's directory is emptied.
#[tokio::test]
async fn a_wipe_waits_for_the_consumers_to_stop_and_empties_the_volume() {
    use ever_one_node_proto::runtime::{NodeState, VolumeMountSpec};
    let engine = Arc::new(FakeEngine::new());
    let helper = Arc::new(FakeHelper::default());
    let (driver, _source) = encrypted_and_plain(&engine, &helper).await;
    let w = crate::workloads::Workloads::new(engine.clone(), None)
        .with_drain(std::time::Duration::ZERO)
        .with_images(driver.clone());
    let p = web(vec![VolumeMountSpec {
        name: "ever-res_v".into(),
        path: "/data".into(),
        ..VolumeMountSpec::default()
    }]);
    let volume = VolumeCreate {
        encrypted: true,
        ..ask("res_v")
    };
    let state = |generation: u64, processes: Vec<_>| NodeState {
        generation,
        processes,
        volumes: vec![volume.clone()],
        ..NodeState::default()
    };
    w.apply(&state(1, vec![p.clone()])).await.unwrap();
    let _ = helper.ran();
    let busy = driver
        .wipe(engine.as_ref(), "ever-res_v")
        .await
        .unwrap_err();
    assert_eq!(busy.0, "conflict", "{busy:?}");
    assert!(busy.1.contains(&p.container_name(0)), "{busy:?}");
    assert!(
        helper.ran().is_empty(),
        "nothing is touched while it is mounted"
    );

    w.apply(&state(2, vec![])).await.unwrap();
    let wiped = driver.wipe(engine.as_ref(), "ever-res_v").await.unwrap();
    assert!(wiped.encrypted, "{wiped:?}");
    let pool = super::IMAGE_POOL_DIR;
    assert_eq!(
        helper.ran(),
        [
            format!("open {IMAGE} {AT} with key-of-res_v"),
            format!("wipe {pool} {AT}"),
        ]
    );
    assert!(driver.is_open("ever-res_v"));

    let dir = crate::volumes::Volumes::new(engine.clone(), "/");
    dir.create(&VolumeCreate {
        driver: NodeDriver::Dir,
        ..ask_volume("res_d")
    })
    .await
    .unwrap();
    driver.wipe(engine.as_ref(), "ever-res_d").await.unwrap();
    let data = format!("{}/volumes/ever-res_d/_data", crate::engine::FAKE_DATA_ROOT);
    assert_eq!(helper.ran(), [format!("wipe {pool} {data}")]);
    let missing = driver
        .wipe(engine.as_ref(), "ever-res_x")
        .await
        .unwrap_err();
    assert_eq!(missing.0, "not_found", "{missing:?}");
}

fn ask_volume(id: &str) -> VolumeCreate {
    ask(id)
}

/// The helper's runs once `n` are recorded (the background task's), at most a minute from now.
async fn wait_for_runs(helper: &FakeHelper, n: usize) -> Vec<String> {
    for _ in 0..6_000 {
        if helper.ran.lock().unwrap().len() >= n {
            return helper.ran();
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    helper.ran()
}

/// Asks for `ask` until it is no longer running (at most a minute): its last state, or its failure.
async fn settle(
    driver: &Arc<ImageDriver>,
    engine: &Arc<FakeEngine>,
    ask: &VolumeRotate,
) -> Result<RotationState, String> {
    for _ in 0..6_000 {
        match driver.reencrypt(engine.as_ref(), ask).await {
            Ok(r) if r.state == RotationState::Running => {}
            Ok(r) => return Ok(r.state),
            Err((_, why)) => return Err(why),
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(RotationState::Running)
}

/// The helper's container takes a re-encryption's throttle as the engine's block IO limits.
#[tokio::test]
async fn the_helper_container_throttles_a_reencryption() {
    let engine = Arc::new(FakeEngine::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let saw = seen.clone();
    engine.answer_one_shots(Arc::new(move |spec| {
        saw.lock().unwrap().push(spec.throttles.clone());
        OneShotOutput {
            exit_code: 0,
            stdout: r#"{"size_mib":64}"#.into(),
            stderr: String::new(),
        }
    }));
    let helper = InContainer::new(engine.clone(), "registry.ever.test/agent@sha256:1");
    assert!(helper.throttles());
    let keys = Keys {
        current: Some("k1".into()),
        next: Some("k2".into()),
    };
    let throttle = crate::engine::DeviceThrottle {
        device: "/dev/loop3".into(),
        read_bps: Some(1024),
        write_bps: Some(1024),
        ..crate::engine::DeviceThrottle::default()
    };
    let op = HelperOp::Reencrypt {
        image: IMAGE.into(),
        mountpoint: AT.into(),
    };
    helper.run_throttled(&op, &keys, &throttle).await.unwrap();
    helper.run(&op, &keys).await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [vec![throttle], vec![]],
        "throttled only when asked"
    );
    assert!(!super::InProcess.throttles());
}

/// The `web` process of `res_a`, mounting `volumes`.
fn web(
    volumes: Vec<ever_one_node_proto::runtime::VolumeMountSpec>,
) -> ever_one_node_proto::runtime::ProcessSpec {
    ever_one_node_proto::runtime::ProcessSpec {
        volumes,
        workspace: "ws_1".into(),
        project: "prj_1".into(),
        environment: "prod".into(),
        resource: "res_a".into(),
        process: "web".into(),
        release: "rel_1".into(),
        image: "ghcr.io/acme/web@sha256:1".into(),
        command: vec![],
        args: vec![],
        env: BTreeMap::default(),
        ports: vec![],
        limits: ever_one_node_proto::runtime::Limits::default(),
        restart: ever_one_node_proto::runtime::Restart::default(),
        user: None,
        template: None,
        spec_hash: None,
        replicas: 1,
        network: ever_one_node_proto::runtime::network_name("prj_1", "prod"),
        aliases: Vec::new(),
        readiness: None,
        liveness: None,
        runtime: None,
        rollout: None,
        stop_grace_s: None,
        depends_on: Vec::new(),
        secret_env: Vec::new(),
        metrics: None,
        files: Vec::new(),
    }
}

/// Decision 11 on the node: an `image` volume's IO limits throttle its loop device for the
/// container (MB as 10^6 bytes), as the engine's block IO limits; a volume with limits that is
/// not an open `image` volume is refused rather than run unthrottled.
#[tokio::test]
async fn io_limits_throttle_an_open_image_volumes_device() {
    use ever_one_node_proto::runtime::{NodeState, VolumeIo, VolumeMountSpec};
    let engine = Arc::new(FakeEngine::new());
    let driver = Arc::new(ImageDriver::new(Arc::new(FakeHelper::default())));
    let w = crate::workloads::Workloads::new(engine.clone(), None).with_images(driver.clone());
    let io = VolumeIo {
        write_mbps: Some(5),
        read_iops: Some(300),
        ..VolumeIo::default()
    };
    let p = web(vec![VolumeMountSpec {
        name: "ever-res_v".into(),
        path: "/data".into(),
        io: Some(io),
        ..VolumeMountSpec::default()
    }]);
    w.apply(&NodeState {
        generation: 1,
        processes: vec![p.clone()],
        volumes: vec![ask("res_v")],
        ..NodeState::default()
    })
    .await
    .unwrap();
    let spec = engine.spec(&p.container_name(0)).unwrap();
    assert_eq!(
        spec.throttles,
        [crate::engine::DeviceThrottle {
            device: "/dev/loop0".into(),
            write_bps: Some(5_000_000),
            read_iops: Some(300),
            ..crate::engine::DeviceThrottle::default()
        }]
    );
    // What the engine is asked: block IO limits on that device, nothing for the others.
    let body = crate::engine::docker::DockerEngine::body(&spec);
    let host = body.host_config.unwrap();
    let write = host.blkio_device_write_bps.unwrap();
    assert_eq!(
        (write[0].path.as_deref(), write[0].rate),
        (Some("/dev/loop0"), Some(5_000_000))
    );
    assert_eq!(host.blkio_device_read_iops.unwrap()[0].rate, Some(300));
    assert!(host.blkio_device_read_bps.is_none() && host.blkio_device_write_iops.is_none());

    // A `dir` volume has no device of its own to throttle.
    let labels = BTreeMap::from([(VOLUME_LABEL.to_owned(), "res_d".to_owned())]);
    engine.create_volume("ever-res_d", &labels).await.unwrap();
    let mut on_dir = web(vec![VolumeMountSpec {
        name: "ever-res_d".into(),
        path: "/data".into(),
        io: Some(io),
        ..VolumeMountSpec::default()
    }]);
    on_dir.resource = "res_b".into();
    let refused = w
        .apply(&NodeState {
            generation: 2,
            processes: vec![on_dir],
            volumes: vec![VolumeCreate {
                driver: NodeDriver::Dir,
                ..ask("res_d")
            }],
            ..NodeState::default()
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("IO limits"), "{refused}");
}
