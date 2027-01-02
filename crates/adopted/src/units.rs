//! [`HostUnits`]: services of the host's service manager (systemd).
//!
//! - `status` is read from files, as the scan reads it: a unit whose control group holds a
//!   process runs; any other unit is stopped (a file cannot tell a failed unit from a stopped
//!   one).
//! - `start`, `stop`, `restart` and `reload` run the service manager's control program, found
//!   only at [`SYSTEMCTL`], with the fixed argument vector `<verb> <unit>`; `logs` runs the
//!   journal's reader, found only at [`JOURNALCTL`], with `-u <unit> -n <n> --no-pager -o
//!   short-iso`. The environment is cleared except `PATH` ([`SAFE_PATH`]) and `LC_ALL=C`, input
//!   is empty, and a program that runs too long is killed.
//! - Only an agent that runs **on the host** controls services ([`controls_services`]: the host
//!   root is `/`, the service manager runs, and the agent is not in a container). An agent in a
//!   container reads the host's files through a mounted root and answers `status` only.
//! - The unit's name must be `<name>.service` in the service manager's own characters, it must
//!   not be a part of the host itself ([`protected`]), and its unit file must exist; otherwise
//!   nothing runs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_discovery_api::adopt::log_lines;
use ever_one_discovery_api::{
    ActAnswer, ActError, Alias, Host, InPlace, Item, LogsAnswer, State, StatusAnswer, Verb,
    admission, kinds, redact,
};
use serde_json::{Value, json};

use crate::own;

/// The id of the probe that finds services (the units probe's own id).
pub const UNITS_PROBE: &str = "units";

/// Where the service manager's control program may be, in this order. Nowhere else.
pub const SYSTEMCTL: &[&str] = &["/usr/bin/systemctl", "/bin/systemctl"];

/// Where the journal's reader may be, in this order. Nowhere else.
pub const JOURNALCTL: &[&str] = &["/usr/bin/journalctl", "/bin/journalctl"];

/// The only `PATH` a program run here sees.
pub const SAFE_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// How long a `start`, `stop` or `restart` may take: the service manager itself waits up to 90
/// seconds by default for a service to start or to stop.
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a `reload` may take.
pub const RELOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// How long reading the journal may take.
pub const LOG_TIMEOUT: Duration = Duration::from_secs(20);

/// The least time that must be left before the command's deadline to start a program at all.
pub const LEAST_TIME: Duration = Duration::from_secs(2);

/// How many of the last lines a program printed are kept when it fails.
pub const OUTPUT_TAIL: usize = 40;

/// The most bytes kept of each of a program's two outputs: the newest ones.
pub const MAX_OUTPUT: usize = 4 * 1024 * 1024;

/// What an agent in a container answers for every verb but `status`.
pub const IN_A_CONTAINER: &str =
    "this agent runs in a container: it can read services but not control them";

/// Why a part of the host itself is refused: the sentence of the one predicate the platform's
/// plan applies too ([`admission::PROTECTED`]).
pub const PROTECTED: &str = admission::PROTECTED;

/// The verbs on a host.
const ON_HOST: &[Verb] = &[
    Verb::Status,
    Verb::Logs,
    Verb::Start,
    Verb::Stop,
    Verb::Restart,
    Verb::Reload,
];

/// Where unit files live (the scan's places).
const UNIT_PLACES: &[&str] = &[
    "/etc/systemd/system",
    "/run/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

/// Where the processes of a running unit are, for cgroup v2, the hybrid layout and cgroup v1.
const CGROUP_SLICES: &[&str] = &[
    "/sys/fs/cgroup/system.slice",
    "/sys/fs/cgroup/unified/system.slice",
    "/sys/fs/cgroup/systemd/system.slice",
];

/// The longest unit name.
const MAX_UNIT: usize = 255;

/// Whether `name` is a service unit's name: `<name>.service`, at most 255 characters, of letters,
/// digits and `@ _ . : -`, not starting with `-` (so it can never read as an option).
#[must_use]
pub fn valid_unit(name: &str) -> bool {
    name.len() <= MAX_UNIT
        && name.strip_suffix(".service").is_some_and(|stem| {
            !stem.is_empty()
                && !stem.starts_with('-')
                && stem.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'@' | b'_' | b'.' | b':' | b'-')
                })
        })
}

/// Whether the unit `name` is a part of the host itself that is never operated as adopted
/// ([`admission::protected_unit`], the list the platform's plan applies too).
#[must_use]
pub fn protected(name: &str) -> bool {
    admission::protected_unit(name)
}

/// Whether an agent whose host root is `host_root`, and whose own filesystem is at `fs_root`
/// (`/` outside tests), may control the host's services: the host root is `/`, the service
/// manager runs (`/run/systemd/system` exists) and the agent is not in a container.
#[must_use]
pub fn controls_services(host_root: &Path, fs_root: &Path) -> bool {
    host_root == Path::new("/")
        && fs_root.join("run/systemd/system").is_dir()
        && !own::in_a_container(fs_root)
}

/// What a program printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ran {
    /// Its exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// What it printed on its standard output: the newest [`MAX_OUTPUT`] bytes, whole lines.
    pub stdout: String,
    /// What it printed on its standard error: the newest [`MAX_OUTPUT`] bytes, whole lines.
    pub stderr: String,
    /// An output was longer than [`MAX_OUTPUT`] and its oldest part was left out.
    pub truncated: bool,
}

/// Why a program did not run to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// It ran longer than it was allowed and was killed.
    TimedOut,
    /// It could not be started.
    Spawn(String),
}

/// Runs a program by its absolute path with a fixed argument vector. Tests script it.
#[async_trait]
pub trait Runner: Send + Sync {
    /// Whether `program` is there to be run.
    fn exists(&self, program: &Path) -> bool;

    /// Runs `program` with `args`, the environment cleared except `PATH` ([`SAFE_PATH`]) and
    /// `LC_ALL=C`, empty input, both outputs captured; kills it after `timeout`.
    ///
    /// # Errors
    /// [`RunError`] when it could not start or did not finish in time.
    async fn run(
        &self,
        program: &Path,
        args: &[String],
        timeout: Duration,
    ) -> Result<Ran, RunError>;
}

/// The real [`Runner`]: child processes of this agent. On platforms other than Unix nothing
/// exists and nothing runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

#[async_trait]
impl Runner for SystemRunner {
    fn exists(&self, program: &Path) -> bool {
        cfg!(unix) && program.is_absolute() && program.is_file()
    }

    async fn run(
        &self,
        program: &Path,
        args: &[String],
        timeout: Duration,
    ) -> Result<Ran, RunError> {
        run_child(program, args, timeout).await
    }
}

#[cfg(unix)]
async fn run_child(program: &Path, args: &[String], timeout: Duration) -> Result<Ran, RunError> {
    use std::process::Stdio;

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", SAFE_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| RunError::Spawn(e.to_string()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let work = async move {
        let ((stdout, cut_out), (stderr, cut_err)) = tokio::join!(
            read_newest(stdout, MAX_OUTPUT),
            read_newest(stderr, MAX_OUTPUT)
        );
        let status = child
            .wait()
            .await
            .map_err(|e| RunError::Spawn(e.to_string()))?;
        Ok(Ran {
            code: status.code(),
            stdout,
            stderr,
            truncated: cut_out || cut_err,
        })
    };
    // On a timeout the future is dropped with the child, which kills it.
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| RunError::TimedOut)?
}

#[cfg(not(unix))]
#[allow(clippy::unused_async, reason = "the same signature as the Unix runner")]
async fn run_child(_program: &Path, _args: &[String], _timeout: Duration) -> Result<Ran, RunError> {
    Err(RunError::Spawn(
        "there is no service manager on this platform".into(),
    ))
}

/// The newest `cap` bytes of `pipe`, read to its end so the program never blocks on a full pipe,
/// and whether an older part was left out. A first line cut by the bound is left out too (a cut
/// line could hide what redaction looks for).
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "programs run on Unix; the tests run everywhere")
)]
pub(crate) async fn read_newest<R>(pipe: Option<R>, cap: usize) -> (String, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;

    let Some(mut pipe) = pipe else {
        return (String::new(), false);
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    let mut dropped = false;
    let mut cut_mid_line = false;
    let mut keep_newest = |kept: &mut Vec<u8>, bound: usize| {
        if kept.len() > bound {
            let excess = kept.len() - bound;
            cut_mid_line = kept[excess - 1] != b'\n';
            kept.drain(..excess);
            dropped = true;
        }
    };
    loop {
        let read = match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        kept.extend_from_slice(&chunk[..read]);
        // Trim now and then, not on every read.
        if kept.len() > cap.saturating_mul(2) {
            keep_newest(&mut kept, cap);
        }
    }
    keep_newest(&mut kept, cap);
    if dropped && cut_mid_line {
        match kept.iter().position(|b| *b == b'\n') {
            Some(end) => drop(kept.drain(..=end)),
            None => kept.clear(),
        }
    }
    (String::from_utf8_lossy(&kept).into_owned(), dropped)
}

/// Services of the host's service manager.
#[derive(Clone)]
pub struct HostUnits {
    files: Host,
    on_host: bool,
    runner: Arc<dyn Runner>,
}

impl std::fmt::Debug for HostUnits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostUnits")
            .field("root", &self.files.root)
            .field("on_host", &self.on_host)
            .finish_non_exhaustive()
    }
}

impl HostUnits {
    /// The services of the host whose root this agent sees at `host_root`, run with `runner`.
    /// The agent controls them only when [`controls_services`] says it runs on the host.
    #[must_use]
    pub fn new(host_root: impl Into<PathBuf>, runner: Arc<dyn Runner>) -> Self {
        let root = host_root.into();
        let on_host = controls_services(&root, Path::new("/"));
        Self {
            files: Host::at(root),
            on_host,
            runner,
        }
    }

    /// The same provider reading the host's files at `root` and controlling services or not:
    /// for tests, whose fixtures are directories.
    #[cfg(test)]
    pub(crate) fn reading(
        root: impl Into<PathBuf>,
        on_host: bool,
        runner: Arc<dyn Runner>,
    ) -> Self {
        Self {
            files: Host::at(root),
            on_host,
            runner,
        }
    }

    /// Whether this agent may control services (it runs on the host).
    #[must_use]
    pub const fn controls(&self) -> bool {
        self.on_host
    }

    /// Whether the unit file of `unit` is in one of the service manager's places.
    fn exists(&self, unit: &str) -> bool {
        UNIT_PLACES
            .iter()
            .any(|dir| self.files.is_file(&format!("{dir}/{unit}")))
    }

    /// The unit's state from its control group.
    fn state(&self, unit: &str) -> State {
        let running = CGROUP_SLICES.iter().any(|slice| {
            let dir = format!("{slice}/{unit}");
            self.files
                .read(&format!("{dir}/cgroup.procs"))
                .is_some_and(|procs| !procs.trim().is_empty())
                || self
                    .files
                    .read(&format!("{dir}/cgroup.events"))
                    .is_some_and(|events| {
                        events
                            .lines()
                            .any(|line| line.split_whitespace().eq(["populated", "1"]))
                    })
        });
        if running {
            State::Running
        } else {
            State::Stopped
        }
    }

    /// The first of `places` the runner finds.
    fn find(&self, places: &[&str]) -> Option<PathBuf> {
        places
            .iter()
            .map(PathBuf::from)
            .find(|program| self.runner.exists(program))
    }

    /// Runs `program` (one of `places`) with `args` for at most `limit`, and never past
    /// `deadline`; a non-zero exit is a failure with the last lines it printed. `controls`: the
    /// program changes a service's state (said when it does not answer in time).
    async fn run(
        &self,
        places: &[&str],
        args: &[String],
        limit: Duration,
        deadline: Option<Instant>,
        controls: bool,
    ) -> Result<Ran, ActError> {
        let Some(program) = self.find(places) else {
            return Err(ActError::Unsupported(format!(
                "the program is not at {}",
                places.join(" or ")
            )));
        };
        let timeout = match deadline {
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                if left < LEAST_TIME {
                    return Err(ActError::failed(
                        "not attempted: the command's time ran out",
                    ));
                }
                // Answer a second before the caller stops waiting.
                limit.min(left.saturating_sub(Duration::from_secs(1)))
            }
            None => limit,
        };
        let shown = format!(
            "{} {}",
            program.file_name().unwrap_or_default().to_string_lossy(),
            args.join(" ")
        );
        match self.runner.run(&program, args, timeout).await {
            Ok(ran) if ran.code == Some(0) => Ok(ran),
            Ok(ran) => Err(ActError::Failed {
                message: match ran.code {
                    Some(code) => format!("`{shown}` exited with {code}"),
                    None => format!("`{shown}` was ended by a signal"),
                },
                output_tail: output_tail(&ran),
            }),
            Err(RunError::TimedOut) if controls => Err(ActError::failed(format!(
                "`{shown}`: the control program did not answer within {} s; the service may \
                 still be changing state",
                timeout.as_secs()
            ))),
            Err(RunError::TimedOut) => Err(ActError::failed(format!(
                "`{shown}` did not answer within {} s",
                timeout.as_secs()
            ))),
            Err(RunError::Spawn(why)) => Err(ActError::failed(format!(
                "`{shown}` could not start: {why}"
            ))),
        }
    }
}

/// The last [`OUTPUT_TAIL`] lines a program printed (its output, then its errors), each without
/// user-info in URLs and at most 1,000 characters.
fn output_tail(ran: &Ran) -> Vec<String> {
    let lines: Vec<&str> = ran
        .stdout
        .lines()
        .chain(ran.stderr.lines())
        .filter(|line| !line.trim().is_empty())
        .collect();
    let skip = lines.len().saturating_sub(OUTPUT_TAIL);
    lines
        .into_iter()
        .skip(skip)
        .map(|line| redact::url(line.trim_end()).chars().take(1_000).collect())
        .collect()
}

/// Whether `line` is a remark of the journal's reader rather than a log line
/// (`-- No entries --`, `-- Boot … --`).
fn journal_remark(line: &str) -> bool {
    line.starts_with("-- ") && line.trim_end().ends_with(" --")
}

#[async_trait]
impl InPlace for HostUnits {
    fn kinds(&self) -> Vec<&'static str> {
        vec![kinds::UNIT]
    }

    fn verbs(&self, kind: &str) -> Vec<Verb> {
        match (kind == kinds::UNIT, self.on_host) {
            (false, _) => Vec::new(),
            (true, true) => ON_HOST.to_vec(),
            (true, false) => vec![Verb::Status],
        }
    }

    /// The units probe finds the services.
    fn probes(&self) -> Vec<&'static str> {
        vec![UNITS_PROBE]
    }

    fn unsupported(&self, kind: &str, verb: Verb) -> String {
        if kind == kinds::UNIT && !self.on_host && ON_HOST.contains(&verb) {
            IN_A_CONTAINER.to_owned()
        } else {
            format!("`{}` is not available for a {kind} here", verb.as_str())
        }
    }

    fn admit(&self, alias: &Alias, _item: &Item) -> Result<(), String> {
        if !valid_unit(&alias.native) {
            return Err("not a service unit's name (`<name>.service`)".to_owned());
        }
        if protected(&alias.native) {
            return Err(PROTECTED.to_owned());
        }
        Ok(())
    }

    async fn act(
        &self,
        alias: &Alias,
        verb: Verb,
        args: &Value,
        deadline: Option<Instant>,
    ) -> Result<Value, ActError> {
        if alias.kind != kinds::UNIT {
            return Err(ActError::Unsupported(format!(
                "the service manager has no {}",
                alias.kind
            )));
        }
        if !self.verbs(kinds::UNIT).contains(&verb) {
            return Err(ActError::Unsupported(self.unsupported(kinds::UNIT, verb)));
        }
        let unit = alias.native.as_str();
        if !valid_unit(unit) {
            return Err(ActError::Refused(
                "the adopted name is not a service unit's name (`<name>.service`)".into(),
            ));
        }
        if protected(unit) {
            return Err(ActError::Refused(PROTECTED.to_owned()));
        }
        if !self.exists(unit) {
            return Err(ActError::NotFound);
        }
        let answer = match verb {
            Verb::Status => json!(StatusAnswer::of(self.state(unit))),
            Verb::Logs => {
                let lines = log_lines(args)?;
                let args = [
                    "-u",
                    unit,
                    "-n",
                    &lines.to_string(),
                    "--no-pager",
                    "-o",
                    "short-iso",
                ]
                .map(str::to_owned)
                .to_vec();
                let ran = self
                    .run(JOURNALCTL, &args, LOG_TIMEOUT, deadline, false)
                    .await?;
                let found = ran
                    .stdout
                    .lines()
                    .filter(|line| !journal_remark(line))
                    .map(str::to_owned);
                let mut answer = LogsAnswer::tail(found, lines);
                answer.truncated |= ran.truncated;
                json!(answer)
            }
            _ => {
                let args = [verb.as_str().to_owned(), unit.to_owned()];
                let limit = if verb == Verb::Reload {
                    RELOAD_TIMEOUT
                } else {
                    CONTROL_TIMEOUT
                };
                self.run(SYSTEMCTL, &args, limit, deadline, true).await?;
                json!(ActAnswer {
                    state: self.state(unit),
                    members: Vec::new(),
                })
            }
        };
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_discovery_api::{ActError, Alias, InPlace, LogsAnswer, Verb};
    use serde_json::{Value, json};

    use super::{
        CONTROL_TIMEOUT, HostUnits, IN_A_CONTAINER, LOG_TIMEOUT, PROTECTED, RELOAD_TIMEOUT, Ran,
        RunError, Runner, controls_services, protected, read_newest, valid_unit,
    };

    /// A runner that answers from a script and records every run.
    #[derive(Default)]
    struct Scripted {
        /// Programs that exist.
        programs: Vec<&'static str>,
        /// What a run answers.
        answer: Option<Result<Ran, RunError>>,
        runs: Mutex<Vec<(String, Vec<String>, Duration)>>,
    }

    impl Scripted {
        fn with_systemd() -> Self {
            Self {
                programs: vec!["/bin/systemctl", "/usr/bin/journalctl"],
                answer: Some(Ok(Ran {
                    code: Some(0),
                    ..Ran::default()
                })),
                ..Self::default()
            }
        }

        fn answering(mut self, answer: Result<Ran, RunError>) -> Self {
            self.answer = Some(answer);
            self
        }

        fn runs(&self) -> Vec<(String, Vec<String>, Duration)> {
            self.runs.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Runner for Scripted {
        fn exists(&self, program: &Path) -> bool {
            self.programs.iter().any(|have| Path::new(have) == program)
        }

        async fn run(
            &self,
            program: &Path,
            args: &[String],
            timeout: Duration,
        ) -> Result<Ran, RunError> {
            self.runs.lock().unwrap().push((
                program.to_string_lossy().replace('\\', "/"),
                args.to_vec(),
                timeout,
            ));
            self.answer
                .clone()
                .unwrap_or_else(|| Err(RunError::Spawn("no script".into())))
        }
    }

    /// A host root with the unit `shop.service` (running) and `idle.service` (stopped).
    fn host(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ever-one-adopted-units-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let units = root.join("etc/systemd/system");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::write(
            units.join("shop.service"),
            "[Service]\nExecStart=/srv/shop\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("lib/systemd/system")).unwrap();
        std::fs::write(
            root.join("lib/systemd/system/idle.service"),
            "[Service]\nExecStart=/srv/idle\n",
        )
        .unwrap();
        let cgroup = root.join("sys/fs/cgroup/system.slice/shop.service");
        std::fs::create_dir_all(&cgroup).unwrap();
        std::fs::write(cgroup.join("cgroup.procs"), "1234\n").unwrap();
        let idle = root.join("sys/fs/cgroup/system.slice/idle.service");
        std::fs::create_dir_all(&idle).unwrap();
        std::fs::write(idle.join("cgroup.procs"), "").unwrap();
        root
    }

    fn unit(native: &str) -> Alias {
        Alias {
            resource: "res_1".into(),
            kind: "unit".into(),
            native: native.into(),
        }
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn only_a_service_unit_name_passes() {
        for good in [
            "shop.service",
            "getty@tty1.service",
            "a_b-c.d:e.service",
            "x.service",
        ] {
            assert!(valid_unit(good), "{good}");
        }
        for bad in [
            "",
            ".service",
            "shop",
            "shop.timer",
            "-shop.service",
            "--now.service",
            "shop service.service",
            "shop;reboot.service",
            "shop/../x.service",
            "shop\n.service",
            "$(x).service",
        ] {
            assert!(!valid_unit(bad), "{bad:?}");
        }
        let longest = format!("{}.service", "a".repeat(247));
        assert!(valid_unit(&longest) && !valid_unit(&format!("a{longest}")));
    }

    #[tokio::test]
    async fn status_comes_from_the_control_group() {
        let root = host("status");
        let runner = Arc::new(Scripted::with_systemd());
        let units = HostUnits::reading(&root, false, runner.clone());
        let running = units
            .act(&unit("shop.service"), Verb::Status, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(running, json!({"state": "running"}));
        let stopped = units
            .act(&unit("idle.service"), Verb::Status, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(stopped, json!({"state": "stopped"}));
        assert_eq!(
            units
                .act(&unit("gone.service"), Verb::Status, &Value::Null, None)
                .await,
            Err(ActError::NotFound)
        );
        assert!(runner.runs().is_empty(), "status runs nothing");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn an_agent_in_a_container_reads_services_and_controls_none() {
        let root = host("container");
        let runner = Arc::new(Scripted::with_systemd());
        let units = HostUnits::new(&root, runner.clone());
        assert!(!units.controls(), "a mounted root is not the host");
        assert_eq!(units.verbs("unit"), vec![Verb::Status]);
        for verb in [
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart,
            Verb::Reload,
        ] {
            assert_eq!(
                units
                    .act(&unit("shop.service"), verb, &Value::Null, None)
                    .await,
                Err(ActError::Unsupported(IN_A_CONTAINER.into())),
                "{verb:?}"
            );
            assert_eq!(units.unsupported("unit", verb), IN_A_CONTAINER);
        }
        assert_eq!(runner.runs(), Vec::<(String, Vec<String>, Duration)>::new());
        // Known-good control: status still answers.
        assert!(
            units
                .act(&unit("shop.service"), Verb::Status, &Value::Null, None)
                .await
                .is_ok()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_an_agent_on_a_systemd_host_outside_a_container_controls_services() {
        let fs = host("markers");
        std::fs::create_dir_all(fs.join("run/systemd/system")).unwrap();
        assert!(
            controls_services(Path::new("/"), &fs),
            "control: on the host"
        );
        // Configuration alone is not enough: a mounted root, or the engine's marker files.
        assert!(!controls_services(Path::new("/host"), &fs));
        std::fs::write(fs.join(".dockerenv"), "").unwrap();
        assert!(!controls_services(Path::new("/"), &fs));
        std::fs::remove_file(fs.join(".dockerenv")).unwrap();
        std::fs::write(fs.join("run/.containerenv"), "").unwrap();
        assert!(!controls_services(Path::new("/"), &fs));
        std::fs::remove_file(fs.join("run/.containerenv")).unwrap();
        assert!(controls_services(Path::new("/"), &fs));
        // No service manager running: nothing to control.
        std::fs::remove_dir_all(fs.join("run/systemd/system")).unwrap();
        assert!(!controls_services(Path::new("/"), &fs));
        std::fs::remove_dir_all(&fs).unwrap();
    }

    #[tokio::test]
    async fn each_verb_runs_the_control_program_with_a_fixed_vector() {
        let root = host("verbs");
        let runner = Arc::new(Scripted::with_systemd());
        let units = HostUnits::reading(&root, true, runner.clone());
        assert_eq!(units.verbs("unit").len(), 6);
        for verb in [Verb::Start, Verb::Stop, Verb::Restart, Verb::Reload] {
            let answer = units
                .act(&unit("shop.service"), verb, &json!({"ignored": "x"}), None)
                .await
                .unwrap();
            assert_eq!(answer, json!({"state": "running"}), "read back from files");
        }
        let runs = runner.runs();
        let expected: Vec<_> = [
            ("start", CONTROL_TIMEOUT),
            ("stop", CONTROL_TIMEOUT),
            ("restart", CONTROL_TIMEOUT),
            ("reload", RELOAD_TIMEOUT),
        ]
        .iter()
        .map(|(verb, timeout)| {
            (
                "/bin/systemctl".to_owned(),
                strings(&[verb, "shop.service"]),
                *timeout,
            )
        })
        .collect();
        // The service manager waits 90 s for a service by default: the bound is longer.
        assert_eq!(CONTROL_TIMEOUT, Duration::from_secs(120));
        assert_eq!(runs, expected, "found at the second place");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn logs_read_the_journal_of_the_unit_only() {
        let root = host("logs");
        let runner = Arc::new(Scripted::with_systemd().answering(Ok(Ran {
            code: Some(0),
            stdout: "-- Logs begin at x, end at y --\n2026-11-13T10:00:00+0000 h shop[1]: up\n2026-11-13T10:00:01+0000 h shop[1]: db postgres://app:hunter2@db/x\n"
                .into(),
            stderr: String::new(),
            truncated: false,
        })));
        let units = HostUnits::reading(&root, true, runner.clone());
        let logs: LogsAnswer = serde_json::from_value(
            units
                .act(
                    &unit("shop.service"),
                    Verb::Logs,
                    &json!({"lines": 30}),
                    None,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            logs.lines,
            vec![
                "2026-11-13T10:00:00+0000 h shop[1]: up",
                "2026-11-13T10:00:01+0000 h shop[1]: db postgres://***@db/x",
            ]
        );
        assert_eq!(
            runner.runs(),
            vec![(
                "/usr/bin/journalctl".to_owned(),
                strings(&[
                    "-u",
                    "shop.service",
                    "-n",
                    "30",
                    "--no-pager",
                    "-o",
                    "short-iso"
                ]),
                LOG_TIMEOUT
            )]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_failure_carries_the_redacted_tail_and_a_timeout_says_so() {
        let root = host("fail");
        let printed: String = (0..60)
            .map(|n| format!("line {n}\n"))
            .chain(["Job failed: see https://ops:hunter2@status.example/x\n".to_owned()])
            .collect();
        let runner = Arc::new(Scripted::with_systemd().answering(Ok(Ran {
            code: Some(1),
            stdout: String::new(),
            stderr: printed,
            truncated: false,
        })));
        let units = HostUnits::reading(&root, true, runner);
        let Err(ActError::Failed {
            message,
            output_tail,
        }) = units
            .act(&unit("shop.service"), Verb::Restart, &Value::Null, None)
            .await
        else {
            panic!("a failure");
        };
        assert_eq!(message, "`systemctl restart shop.service` exited with 1");
        assert_eq!(output_tail.len(), 40);
        assert_eq!(output_tail[0], "line 21");
        let last = output_tail.last().unwrap();
        assert!(!last.contains("hunter2") && last.contains("@status.example/x"));

        let slow = Arc::new(Scripted::with_systemd().answering(Err(RunError::TimedOut)));
        let units = HostUnits::reading(&root, true, slow);
        assert_eq!(
            units
                .act(&unit("shop.service"), Verb::Stop, &Value::Null, None)
                .await,
            Err(ActError::failed(
                "`systemctl stop shop.service`: the control program did not answer within 120 s; \
                 the service may still be changing state"
            ))
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn nothing_runs_for_a_bad_name_a_missing_unit_or_a_missing_program() {
        let root = host("refuse");
        let runner = Arc::new(Scripted::with_systemd());
        let units = HostUnits::reading(&root, true, runner.clone());
        for bad in [
            "-shop.service",
            "shop",
            "shop.service --now",
            "../x.service",
        ] {
            assert!(
                matches!(
                    units.act(&unit(bad), Verb::Stop, &Value::Null, None).await,
                    Err(ActError::Refused(_))
                ),
                "{bad}"
            );
        }
        assert_eq!(
            units
                .act(&unit("gone.service"), Verb::Stop, &Value::Null, None)
                .await,
            Err(ActError::NotFound)
        );
        assert!(matches!(
            units
                .act(&unit("shop.service"), Verb::Exec, &Value::Null, None)
                .await,
            Err(ActError::Unsupported(_))
        ));
        assert!(runner.runs().is_empty(), "{:?}", runner.runs());
        // Known-good control: the same provider runs a good unit.
        units
            .act(&unit("shop.service"), Verb::Stop, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(runner.runs().len(), 1);
        // Without the control program nothing runs either.
        let bare = Arc::new(Scripted::default());
        let units = HostUnits::reading(&root, true, bare.clone());
        assert!(matches!(
            units
                .act(&unit("shop.service"), Verb::Stop, &Value::Null, None)
                .await,
            Err(ActError::Unsupported(_))
        ));
        assert_eq!(bare.runs(), Vec::<(String, Vec<String>, Duration)>::new());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parts_of_the_host_are_protected_by_name_and_template() {
        for name in [
            "sshd.service",
            "ssh.service",
            "sshd@0-10.0.0.1:22-10.0.0.2:5000.service",
            "debug-shell.service",
            "emergency.service",
            "rescue.service",
            "getty@tty1.service",
            "serial-getty@ttyS0.service",
            "systemd-journald.service",
            "dbus.service",
            "dbus-broker.service",
            "docker.service",
            "containerd.service",
            "podman.service",
            "ever-node.service",
            "nftables.service",
            "firewalld.service",
            "ufw.service",
            "iptables-restore.service",
            "networking.service",
            "network-online.service",
            "NetworkManager.service",
            "NetworkManager-wait-online.service",
            "cron.service",
            "crond.service",
            "sudo.service",
            "polkit.service",
            "auditd.service",
        ] {
            assert!(protected(name), "{name}");
        }
        // Known-good controls: a person's own services, including ones that merely start alike.
        for name in [
            "shop.service",
            "docker-shop.service",
            "sshd-tunnel-app.service",
            "cronicle.service",
            "my-podman-app.service",
        ] {
            assert!(!protected(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_protected_unit_is_never_admitted_nor_acted_on() {
        let root = host("protected");
        std::fs::write(root.join("etc/systemd/system/sshd.service"), "[Service]\n").unwrap();
        let runner = Arc::new(Scripted::with_systemd());
        let units = HostUnits::reading(&root, true, runner.clone());
        let item = ever_one_discovery_api::Item::new("unit", "sshd.service", "sshd");
        assert_eq!(
            units.admit(&unit("sshd.service"), &item),
            Err(PROTECTED.to_owned())
        );
        for verb in [Verb::Logs, Verb::Stop, Verb::Status] {
            assert_eq!(
                units
                    .act(&unit("sshd.service"), verb, &Value::Null, None)
                    .await,
                Err(ActError::Refused(PROTECTED.to_owned())),
                "{verb:?}"
            );
        }
        assert_eq!(runner.runs(), Vec::<(String, Vec<String>, Duration)>::new());
        // Control: a person's service is admitted and acted on.
        let shop = ever_one_discovery_api::Item::new("unit", "shop.service", "shop");
        assert_eq!(units.admit(&unit("shop.service"), &shop), Ok(()));
        assert!(
            units.admit(&unit("shop"), &shop).is_err(),
            "not a unit name"
        );
        units
            .act(&unit("shop.service"), Verb::Stop, &Value::Null, None)
            .await
            .unwrap();
        assert_eq!(runner.runs().len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_program_is_not_started_without_time_and_never_outlives_the_deadline() {
        let root = host("deadline");
        let runner = Arc::new(Scripted::with_systemd());
        let units = HostUnits::reading(&root, true, runner.clone());
        let soon = Some(std::time::Instant::now() + Duration::from_millis(500));
        assert_eq!(
            units
                .act(&unit("shop.service"), Verb::Stop, &Value::Null, soon)
                .await,
            Err(ActError::failed(
                "not attempted: the command's time ran out"
            ))
        );
        assert_eq!(runner.runs(), Vec::new());
        // With 100 s left the program gets less than that, not its full 120 s.
        let later = Some(std::time::Instant::now() + Duration::from_secs(100));
        units
            .act(&unit("shop.service"), Verb::Stop, &Value::Null, later)
            .await
            .unwrap();
        let given = runner.runs()[0].2;
        assert!(
            given < Duration::from_secs(100) && given > Duration::from_secs(30),
            "{given:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn only_the_newest_output_is_kept_and_a_cut_line_is_dropped() {
        let text = b"aaaa\nbbbb\ncccc\n";
        // The bound falls on a line end: every kept line is whole.
        assert_eq!(
            read_newest(Some(&text[..]), 10).await,
            ("bbbb\ncccc\n".to_owned(), true)
        );
        // The bound falls inside a line: that line is dropped, never shown cut.
        assert_eq!(
            read_newest(Some(&text[..]), 8).await,
            ("cccc\n".to_owned(), true)
        );
        let url = b"x postgres://app:hunter2@db/x\nlast\n";
        let (kept, cut) = read_newest(Some(&url[..]), 12).await;
        assert_eq!((kept.as_str(), cut), ("last\n", true));
        // Control: within the bound nothing is left out.
        assert_eq!(
            read_newest(Some(&text[..]), 100).await,
            (String::from_utf8_lossy(text).into_owned(), false)
        );
        assert_eq!(
            read_newest(None::<&[u8]>, 100).await,
            (String::new(), false)
        );
    }

    #[tokio::test]
    async fn a_journal_cut_at_the_bound_says_so() {
        let root = host("cut");
        let runner = Arc::new(Scripted::with_systemd().answering(Ok(Ran {
            code: Some(0),
            stdout: "newest line\n".into(),
            stderr: String::new(),
            truncated: true,
        })));
        let units = HostUnits::reading(&root, true, runner);
        let logs: LogsAnswer = serde_json::from_value(
            units
                .act(&unit("shop.service"), Verb::Logs, &Value::Null, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(logs.lines, vec!["newest line"]);
        assert!(logs.truncated);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_system_runner_clears_the_environment_and_kills_at_its_timeout() {
        use super::{SAFE_PATH, SystemRunner};

        let runner = SystemRunner;
        assert!(runner.exists(Path::new("/bin/sh")));
        let ran = runner
            .run(
                Path::new("/bin/sh"),
                &strings(&["-c", "echo \"$PATH|$HOME|$LC_ALL\"; echo oops >&2; exit 3"]),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert_eq!(ran.code, Some(3));
        assert_eq!(ran.stdout.trim(), format!("{SAFE_PATH}||C"));
        assert_eq!(ran.stderr.trim(), "oops");
        // At its timeout the program is killed, not left running: it writes its pid, then
        // becomes `sleep` (same pid), and after the timeout that pid is gone or a zombie. A timeout
        // that passed before the program wrote its pid shows nothing: it gets a longer one.
        let pid_file =
            std::env::temp_dir().join(format!("ever-one-adopted-pid-{}", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!("echo $$ > {}; exec sleep 600", pid_file.display());
        let mut pid: Option<u32> = None;
        for timeout in [500, 5_000, 60_000] {
            let started = std::time::Instant::now();
            assert_eq!(
                runner
                    .run(
                        Path::new("/bin/sh"),
                        &strings(&["-c", &script]),
                        Duration::from_millis(timeout),
                    )
                    .await,
                Err(RunError::TimedOut)
            );
            assert!(started.elapsed() < Duration::from_mins(5));
            pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            if pid.is_some() {
                break;
            }
        }
        let pid = pid.expect("the program wrote its pid");
        let gone = || match std::fs::read_to_string(format!("/proc/{pid}/status")) {
            Err(_) => true,
            Ok(status) => status.lines().any(|line| {
                line.starts_with("State:") && (line.contains("Z (") || line.contains("X ("))
            }),
        };
        let waited = std::time::Instant::now();
        while !gone() {
            assert!(
                waited.elapsed() < Duration::from_mins(1),
                "the program {pid} survived its timeout"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_file(&pid_file);
    }
}
