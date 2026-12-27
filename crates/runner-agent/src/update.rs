//! `agent.update` and the boot trial (spec 025 / H04 decision 15).
//!
//! - **Verified before use**: the order names the version, the architecture, the binary's
//!   address and SHA-256, and the release key's signature over
//!   [`ever_one_node_proto::release::release_message`]. The agent checks the signature against
//!   the release keys it trusts (one built into the binary, and the one pinned at enrolment),
//!   downloads the binary, checks its SHA-256, and only then swaps it in. A mismatch refuses
//!   the update and changes nothing (A-H04-10).
//! - **Stepping**: an agent older than the order's `min_from` refuses, naming the version to
//!   update to first.
//! - **The boot trial**: the previous binary is kept as `ever-node.prev`, and `update.json` in
//!   the state directory records the trial. Each start of the new binary counts; once it has
//!   been linked for a minute it confirms itself. After three unconfirmed starts, the next start
//!   puts the previous binary back and restarts.
//!
//! Only the host-service packaging updates itself (the binary at `/usr/local/bin/ever-node`);
//! a containerised agent is updated by its installer.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_node_proto::command::{Command, ErrorCode, Failure, Outcome};
use ever_one_node_proto::release::{UpdateOrder, older, release_message};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::link::{CommandHandler, TaskContext};

/// Where the host-service binary lives (a host path).
pub const BINARY: &str = "/usr/local/bin/ever-node";
/// The largest binary the agent downloads.
const MAX_BYTES: u64 = 256 << 20;
/// Unconfirmed starts after which the previous binary comes back.
pub const TRIAL_STARTS: u32 = 3;
/// How long the new binary must stay linked to confirm itself.
pub const CONFIRM_AFTER: Duration = Duration::from_secs(60);

/// Lower-case hex of `bytes`.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// This build's version.
#[must_use]
pub fn current() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// This host's architecture, as releases name it.
#[must_use]
pub fn arch() -> &'static str {
    std::env::consts::ARCH
}

/// The release keys a node trusts (raw Ed25519 public keys).
pub trait ReleaseKeys: Send + Sync {
    /// The keys.
    fn keys(&self) -> Vec<Vec<u8>>;
}

/// The key built into this binary (`EVER_ONE_RELEASE_KEY`, base64, at build time) and the one
/// pinned at enrolment.
pub struct NodeReleaseKeys(pub crate::identity::Identity);

impl ReleaseKeys for NodeReleaseKeys {
    fn keys(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if let Some(built) = option_env!("EVER_ONE_RELEASE_KEY")
            .and_then(|k| STANDARD.decode(k.trim()).ok())
            .filter(|k| k.len() == 32)
        {
            out.push(built);
        }
        if let Some(pinned) = self.0.release_key() {
            out.push(pinned);
        }
        out
    }
}

/// Restarts the agent's service (the new binary starts; this process ends).
pub trait Restart: Send + Sync {
    /// Restarts.
    fn restart(&self);
}

/// `systemctl restart ever-one-agent.service`, on the real host only.
pub struct SystemRestart {
    root: PathBuf,
}

impl SystemRestart {
    /// The service manager of the host whose root is `root` (nothing happens unless it is `/`).
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }
}

impl Restart for SystemRestart {
    fn restart(&self) {
        if self.root != Path::new("/") {
            return;
        }
        let spawned = std::process::Command::new("systemctl")
            .args(["restart", "ever-one-agent.service"])
            .spawn();
        if let Err(e) = spawned {
            tracing::error!(error = %e, "update: the agent could not restart");
        }
    }
}

/// The boot trial, in `<state>/update.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TrialState {
    /// The version on trial.
    pub version: String,
    /// The version it replaced.
    pub previous: String,
    /// Starts of the new version so far.
    pub starts: u32,
    /// It stayed linked long enough.
    pub confirmed: bool,
    /// The previous binary was put back.
    #[serde(default)]
    pub rolled_back: bool,
}

fn trial_path(state_dir: &Path) -> PathBuf {
    state_dir.join("update.json")
}

fn read_trial(state_dir: &Path) -> Option<TrialState> {
    serde_json::from_slice(&std::fs::read(trial_path(state_dir)).ok()?).ok()
}

fn write_trial(state_dir: &Path, trial: &TrialState) {
    let written = serde_json::to_vec(trial)
        .map_err(std::io::Error::other)
        .and_then(|b| std::fs::write(trial_path(state_dir), b));
    if let Err(e) = written {
        tracing::error!(error = %e, "update: the trial could not be written");
    }
}

/// What the start found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trial {
    /// No update on trial.
    None,
    /// The new version is on trial, this many starts in.
    Started(u32),
    /// Too many unconfirmed starts: the previous binary is back and the service restarts.
    RolledBack,
}

/// Counts this start of a version on trial; past [`TRIAL_STARTS`] puts `binary.prev` back.
pub fn boot_trial(state_dir: &Path, binary: &Path, version: &str, restart: &dyn Restart) -> Trial {
    let Some(mut trial) = read_trial(state_dir) else {
        return Trial::None;
    };
    if trial.confirmed || trial.rolled_back || trial.version != version {
        return Trial::None;
    }
    trial.starts += 1;
    if trial.starts <= TRIAL_STARTS {
        write_trial(state_dir, &trial);
        return Trial::Started(trial.starts);
    }
    let previous = binary.with_extension("prev");
    match std::fs::rename(&previous, binary) {
        Ok(()) => {
            tracing::error!(version = %trial.version, back_to = %trial.previous, "update: the new version never confirmed; the previous one is back");
            trial.rolled_back = true;
            write_trial(state_dir, &trial);
            restart.restart();
            Trial::RolledBack
        }
        Err(e) => {
            tracing::error!(error = %e, "update: the previous binary could not be put back");
            write_trial(state_dir, &trial);
            Trial::Started(trial.starts)
        }
    }
}

/// Confirms the version on trial (it has stayed linked).
pub fn confirm(state_dir: &Path) {
    if let Some(mut trial) = read_trial(state_dir)
        && !trial.confirmed
        && !trial.rolled_back
    {
        trial.confirmed = true;
        write_trial(state_dir, &trial);
        tracing::info!(version = %trial.version, "update: the new version confirmed itself");
    }
}

/// `agent.update` (a task).
pub struct Update {
    root: PathBuf,
    state_dir: Option<PathBuf>,
    http: reqwest::Client,
    keys: Arc<dyn ReleaseKeys>,
    restart: Arc<dyn Restart>,
    /// The version this agent runs (a test runs as another).
    pub version: String,
    /// The architecture (a test runs as another).
    pub arch: String,
    /// Waits before restarting, so the answer reaches One.
    pub restart_after: Duration,
}

impl Update {
    /// The command for the host at `root`.
    #[must_use]
    pub fn new(
        root: &Path,
        state_dir: Option<&Path>,
        http: reqwest::Client,
        keys: Arc<dyn ReleaseKeys>,
        restart: Arc<dyn Restart>,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            state_dir: state_dir.map(Path::to_path_buf),
            http,
            keys,
            restart,
            version: current().to_owned(),
            arch: arch().to_owned(),
            restart_after: Duration::from_secs(3),
        }
    }

    fn binary(&self) -> PathBuf {
        self.root.join(BINARY.trim_start_matches('/'))
    }

    fn verified(&self, order: &UpdateOrder) -> bool {
        let Ok(signature) = STANDARD.decode(order.signature.trim()) else {
            return false;
        };
        let message = release_message(&order.version, &order.arch, &order.sha256);
        self.keys.keys().iter().any(|key| {
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
                .verify(&message, &signature)
                .is_ok()
        })
    }

    async fn download(&self, url: &str, to: &Path) -> Result<String, String> {
        use tokio::io::AsyncWriteExt as _;
        let mut answer = self
            .http
            .get(url)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !answer.status().is_success() {
            return Err(format!("the binary's address answered {}", answer.status()));
        }
        let mut file = tokio::fs::File::create(to)
            .await
            .map_err(|e| e.to_string())?;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        let mut size = 0u64;
        while let Some(chunk) = answer
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            size += chunk.len() as u64;
            if size > MAX_BYTES {
                return Err("the binary is larger than 256 MiB".into());
            }
            digest.update(&chunk);
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        file.flush().await.map_err(|e| e.to_string())?;
        Ok(hex(digest.finish().as_ref()))
    }

    /// The order's checks, before anything is downloaded: `Err` is the answer.
    fn check(&self, command: &Command) -> Result<UpdateOrder, Box<Outcome>> {
        let order: UpdateOrder = serde_json::from_value(command.payload.clone())
            .map_err(|e| Outcome::error(ErrorCode::INVALID, format!("the update order: {e}")))?;
        if order.arch != self.arch {
            return Err(Box::new(Outcome::error(
                ErrorCode::INVALID,
                format!(
                    "the release is for {}, this node is {}",
                    order.arch, self.arch
                ),
            )));
        }
        if order.version == self.version {
            return Err(Box::new(Outcome::Ok {
                value: json!({ "version": self.version, "already": true }),
            }));
        }
        if let Some(step) = order
            .min_from
            .as_deref()
            .filter(|m| older(&self.version, m))
        {
            return Err(Box::new(Outcome::failed(
                format!("this agent ({}) is older than {step}", self.version),
                Failure::new(
                    "check",
                    format!("update to {step} first, then to {}", order.version),
                ),
            )));
        }
        if self.keys.keys().is_empty() {
            return Err(Box::new(Outcome::error(
                ErrorCode::FORBIDDEN,
                "no release key is trusted on this node: updates are off",
            )));
        }
        if !self.verified(&order) {
            return Err(Box::new(Outcome::error(
                ErrorCode::FORBIDDEN,
                "the release's signature does not verify: nothing was changed",
            )));
        }
        Ok(order)
    }

    async fn run(&self, command: &Command, task: Option<&TaskContext>) -> Outcome {
        let order = match self.check(command) {
            Ok(order) => order,
            Err(answer) => return *answer,
        };
        let binary = self.binary();
        if !binary.exists() {
            return Outcome::error(
                ErrorCode::UNSUPPORTED,
                format!("this agent does not run from {BINARY}: its installer updates it"),
            );
        }
        let Some(state_dir) = self.state_dir.clone() else {
            return Outcome::error(
                ErrorCode::UNSUPPORTED,
                "this agent keeps no state: it cannot run a boot trial",
            );
        };
        let staged = binary.with_extension("new");
        if let Some(task) = task {
            task.progress(json!({ "step": "download", "version": order.version }));
        }
        let sum = match self.download(&order.url, &staged).await {
            Ok(sum) => sum,
            Err(e) => {
                let _ = std::fs::remove_file(&staged);
                return Outcome::failed(
                    e,
                    Failure::new(
                        "download",
                        "check the release's address and send the order again",
                    ),
                );
            }
        };
        if !sum.eq_ignore_ascii_case(&order.sha256) {
            let _ = std::fs::remove_file(&staged);
            return Outcome::failed(
                "the binary's SHA-256 does not match the release: nothing was changed",
                Failure::new(
                    "verify",
                    "publish the release again with the binary's digest",
                ),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if let Err(e) =
                std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
            {
                return Outcome::failed(
                    e.to_string(),
                    Failure::new("install", "check the binary's directory"),
                );
            }
        }
        // The trial is written before the swap: a crash between the two then never leaves a new
        // binary running without its trial (a trial for a version that does not run is ignored).
        write_trial(
            &state_dir,
            &TrialState {
                version: order.version.clone(),
                previous: self.version.clone(),
                starts: 0,
                confirmed: false,
                rolled_back: false,
            },
        );
        let swapped = std::fs::copy(&binary, binary.with_extension("prev"))
            .and_then(|_| std::fs::rename(&staged, &binary));
        if let Err(e) = swapped {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(trial_path(&state_dir));
            return Outcome::failed(
                e.to_string(),
                Failure::new("install", "check the binary's directory"),
            );
        }
        let (restart, wait) = (self.restart.clone(), self.restart_after);
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            restart.restart();
        });
        Outcome::Ok {
            value: json!({ "version": order.version, "previous": self.version, "restarting": true }),
        }
    }
}

#[async_trait]
impl CommandHandler for Update {
    async fn handle(&self, command: &Command) -> Outcome {
        self.run(command, None).await
    }

    fn is_task(&self) -> bool {
        true
    }

    async fn run_task(&self, command: &Command, task: &TaskContext) -> Outcome {
        self.run(command, Some(task)).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ever_one_node_proto::command::{Command, Outcome};
    use ever_one_node_proto::release::release_message;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use serde_json::json;

    use super::{BINARY, ReleaseKeys, Restart, Trial, TrialState, Update, boot_trial, confirm};
    use crate::link::CommandHandler as _;

    struct Keys(Vec<Vec<u8>>);
    impl ReleaseKeys for Keys {
        fn keys(&self) -> Vec<Vec<u8>> {
            self.0.clone()
        }
    }

    #[derive(Default)]
    struct Restarts(AtomicUsize);
    impl Restart for Restarts {
        fn restart(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn pair() -> Ed25519KeyPair {
        let rng = ring::rand::SystemRandom::new();
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap()
    }

    /// Serves `body` at `/ever-node` on a local port.
    async fn serve(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}/ever-node")
    }

    fn sha(bytes: &[u8]) -> String {
        super::hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
    }

    fn order(url: &str, version: &str, sum: &str, by: &Ed25519KeyPair) -> serde_json::Value {
        let signature = STANDARD.encode(by.sign(&release_message(version, "x86_64", sum)).as_ref());
        json!({ "version": version, "arch": "x86_64", "url": url, "sha256": sum, "signature": signature })
    }

    fn command(payload: serde_json::Value) -> Command {
        Command {
            id: "cmd_1".into(),
            key: "k1".into(),
            name: "agent.update".into(),
            payload,
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        }
    }

    fn host() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("ever-one-update-{}", ulid::Ulid::new()));
        let binary = root.join(BINARY.trim_start_matches('/'));
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"old").unwrap();
        std::fs::create_dir_all(root.join("var/lib/ever-one")).unwrap();
        (root, binary)
    }

    fn update(root: &Path, key: &Ed25519KeyPair, restarts: Arc<Restarts>) -> Update {
        let mut u = Update::new(
            root,
            Some(&root.join("var/lib/ever-one")),
            reqwest::Client::new(),
            Arc::new(Keys(vec![key.public_key().as_ref().to_vec()])),
            restarts,
        );
        u.version = "0.3.0".into();
        u.arch = "x86_64".into();
        u.restart_after = Duration::from_millis(10);
        u
    }

    fn code(outcome: &Outcome) -> String {
        match outcome {
            Outcome::Error { code, .. } => code.as_str().to_owned(),
            other => format!("{other:?}"),
        }
    }

    /// A-H04-10: a release whose signature or digest does not match is refused and changes
    /// nothing; a good one swaps the binary, keeps the previous one and restarts.
    #[tokio::test]
    async fn only_a_signed_release_with_its_digest_replaces_the_binary() {
        let (root, binary) = host();
        let (signer, stranger) = (pair(), pair());
        let restarts = Arc::new(Restarts::default());
        let u = update(&root, &signer, restarts.clone());
        let new = b"new binary".to_vec();
        let url = serve(new.clone()).await;

        let unsigned = u
            .handle(&command(order(&url, "0.4.0", &sha(&new), &stranger)))
            .await;
        assert_eq!(code(&unsigned), "forbidden");
        let wrong_sum = u
            .handle(&command(order(&url, "0.4.0", &sha(b"other"), &signer)))
            .await;
        assert_eq!(code(&wrong_sum), "failed");
        assert_eq!(std::fs::read(&binary).unwrap(), b"old", "nothing changed");
        assert!(!binary.with_extension("new").exists());

        let mut stepped = order(&url, "0.4.0", &sha(&new), &signer);
        stepped["min_from"] = json!("0.3.5");
        let Outcome::Error { failure, .. } = u.handle(&command(stepped)).await else {
            panic!("refused");
        };
        assert!(failure.unwrap().next_step.contains("0.3.5"));

        // Known-good control.
        let done = u
            .handle(&command(order(&url, "0.4.0", &sha(&new), &signer)))
            .await;
        assert!(matches!(done, Outcome::Ok { .. }), "{done:?}");
        assert_eq!(std::fs::read(&binary).unwrap(), new);
        assert_eq!(
            std::fs::read(binary.with_extension("prev")).unwrap(),
            b"old"
        );
        for _ in 0..1_200 {
            if restarts.0.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(restarts.0.load(Ordering::SeqCst), 1);
        let same = u
            .handle(&command(order(&url, "0.3.0", &sha(&new), &signer)))
            .await;
        assert!(matches!(same, Outcome::Ok { value } if value["already"] == true));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A new version that never confirms is replaced by the previous one at its fourth start; a
    /// confirmed one stays.
    #[test]
    fn three_unconfirmed_starts_bring_the_previous_binary_back() {
        let (root, binary) = host();
        let state = root.join("var/lib/ever-one");
        std::fs::write(&binary, b"new").unwrap();
        std::fs::write(binary.with_extension("prev"), b"old").unwrap();
        let trial = TrialState {
            version: "0.4.0".into(),
            previous: "0.3.0".into(),
            ..TrialState::default()
        };
        std::fs::write(
            state.join("update.json"),
            serde_json::to_vec(&trial).unwrap(),
        )
        .unwrap();
        let restarts = Restarts::default();
        for n in 1..=3 {
            assert_eq!(
                boot_trial(&state, &binary, "0.4.0", &restarts),
                Trial::Started(n)
            );
        }
        assert_eq!(
            boot_trial(&state, &binary, "0.4.0", &restarts),
            Trial::RolledBack
        );
        assert_eq!(std::fs::read(&binary).unwrap(), b"old");
        assert_eq!(restarts.0.load(Ordering::SeqCst), 1);
        // The old binary starts: no trial for it.
        assert_eq!(boot_trial(&state, &binary, "0.3.0", &restarts), Trial::None);

        // Known-good control: a version that confirms stays.
        std::fs::write(
            state.join("update.json"),
            serde_json::to_vec(&trial).unwrap(),
        )
        .unwrap();
        assert_eq!(
            boot_trial(&state, &binary, "0.4.0", &restarts),
            Trial::Started(1)
        );
        confirm(&state);
        for _ in 0..5 {
            assert_eq!(boot_trial(&state, &binary, "0.4.0", &restarts), Trial::None);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
