//! Operator sessions (IA §12 phase 1; spec 016 decision 29): one tmux server for uid `agent` on
//! `/run/ever-instance-agent/tmux/agent.sock` (started through the launcher as `agent`, in the
//! foreground, and reached only by `agent`), a session `run-<short>` per run with window 0
//! `watch <run>` and window 1 a shell in the worktree; `attach` asks the supervisor over
//! `attach.sock` and runs the tmux client as `agent` under `script`, which records what the
//! operator saw as the supervisor's user; the recording is turned into asciicast v2, redacted and
//! uploaded on detach.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::launcher::{LaunchSpec, Launcher};

/// An attach request (the `attach` helper → `attach.sock`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SessionRequest {
    /// Open a session on a run.
    Attach {
        /// The run.
        run_id: String,
        /// `view`, `drive`, `takeover`.
        mode: crate::adapters::AttachMode,
        /// Who (the sudo user, or `ever-ops`).
        operator: String,
        /// `tailscale_ssh` or `session_broker`.
        via: String,
    },
    /// The helper's tmux client ended.
    Detached {
        /// The session.
        session_id: String,
    },
    /// `attach --release <run> [--note]`: resume the run.
    Release {
        /// The run.
        run_id: String,
        /// The operator's instruction.
        note: Option<String>,
        /// Who.
        operator: String,
    },
    /// `watch <run>`: stream the run's events.
    Watch {
        /// The run.
        run_id: String,
    },
}

/// What `attach` gets back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachGrant {
    /// The session id (audit).
    pub session_id: String,
    /// The tmux socket.
    pub tmux_socket: PathBuf,
    /// The tmux target.
    pub target: String,
    /// Read-only.
    pub read_only: bool,
    /// Where the helper records (`<base>.out`, `<base>.timing`), when sessions are recorded.
    #[serde(default)]
    pub recording: Option<PathBuf>,
    /// The tmux server's user (`agent`): the helper runs the client as this user.
    #[serde(default)]
    pub tmux_as: Option<String>,
    /// The recording's user (the supervisor's, `ever-agent`): the helper runs `script` as it.
    #[serde(default)]
    pub record_as: Option<String>,
}

/// A user name the helper may pass to `sudo -u`.
#[must_use]
pub fn plain_user(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

/// Uploads a file through the controller (`POST /v1/instance/uploads`, then the presigned URL).
#[async_trait::async_trait]
pub trait Uploader: Send + Sync + 'static {
    /// Uploads `bytes`; returns the upload's key.
    async fn upload(
        &self,
        kind: &str,
        content_type: &str,
        bytes: Vec<u8>,
        task_id: Option<String>,
    ) -> anyhow::Result<String>;
}

/// The controller's upload route over mTLS.
#[derive(Debug, Clone)]
pub struct ControllerUploader {
    /// The mTLS client.
    pub client: Arc<crate::identity::MtlsClient>,
    /// The Runtime API base.
    pub api_url: String,
}

#[async_trait::async_trait]
impl Uploader for ControllerUploader {
    async fn upload(
        &self,
        kind: &str,
        content_type: &str,
        bytes: Vec<u8>,
        task_id: Option<String>,
    ) -> anyhow::Result<String> {
        use ever_one_instance_proto::routes::{UploadGrant, UploadRequest};
        let grant: UploadGrant = self
            .client
            .get()
            .post(format!(
                "{}{}",
                self.api_url.trim_end_matches('/'),
                ever_one_instance_proto::paths::UPLOADS
            ))
            .json(&UploadRequest {
                kind: kind.to_owned(),
                content_type: content_type.to_owned(),
                bytes: bytes.len() as u64,
                sha256: crate::release::sha256_hex(&bytes),
                task_id,
            })
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("uploads: {}", e.without_url()))?
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("uploads: {}", e.without_url()))?
            .json()
            .await?;
        let method =
            reqwest::Method::from_bytes(grant.method.as_bytes()).unwrap_or(reqwest::Method::PUT);
        let mut put = self.client.get().request(method, &grant.url).body(bytes);
        for (k, v) in &grant.headers {
            put = put.header(k, v);
        }
        put.send()
            .await
            .map_err(|e| anyhow::anyhow!("upload: {}", e.without_url()))?
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("upload: {}", e.without_url()))?;
        Ok(grant.upload_id)
    }
}

/// The tmux layout of the runs.
#[derive(Clone)]
pub struct Sessions {
    /// The launcher (tmux runs as `agent`).
    pub launcher: Arc<dyn Launcher>,
    /// `/run/ever-instance-agent/tmux/agent.sock`.
    pub socket: PathBuf,
    /// `ever-instance-agent`.
    pub agent_bin: PathBuf,
    /// Where recordings are written (`/var/lib/ever-instance-agent/recordings`).
    pub recordings: PathBuf,
    /// `tmux`.
    pub tmux: PathBuf,
    /// `attach.sock` (window 0's `watch` reads the run's events there).
    pub attach_socket: PathBuf,
    /// The tmux server this process started (`tmux -D`, a long-lived launcher process).
    pub server: Arc<tokio::sync::Mutex<Option<crate::launcher::Process>>>,
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sessions")
            .field("socket", &self.socket)
            .finish_non_exhaustive()
    }
}

/// `run-<short>`: tmux session names stay short and safe.
#[must_use]
pub fn session_name(run_id: &str) -> String {
    let short: String = run_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_lowercase();
    let tail = short.len().saturating_sub(10);
    format!("run-{}", &short[tail..])
}

/// A grant's tmux target: `run-<short>:<window>`, window 0 to 2.
#[must_use]
pub fn valid_target(target: &str) -> bool {
    let Some((session, window)) = target.split_once(':') else {
        return false;
    };
    let Some(short) = session.strip_prefix("run-") else {
        return false;
    };
    (1..=10).contains(&short.len())
        && short
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && matches!(window, "0" | "1" | "2")
}

/// A path the helper puts on a command line: absolute, and only `[A-Za-z0-9/._-]`.
#[must_use]
pub fn plain_path(path: &Path) -> bool {
    let text = path.display().to_string();
    text.starts_with('/')
        && !text.contains("..")
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
}

impl Sessions {
    async fn tmux(&self, args: &[&str]) -> anyhow::Result<i32> {
        let mut command = vec![
            self.tmux.display().to_string(),
            "-S".to_owned(),
            self.socket.display().to_string(),
        ];
        command.extend(args.iter().map(|a| (*a).to_owned()));
        let (code, tail) = self
            .launcher
            .oneshot(LaunchSpec {
                name: format!("tmux_{}", ulid::Ulid::new().to_string().to_lowercase()),
                argv: command,
                cwd: std::env::temp_dir(),
                env: vec![
                    ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
                    ("TERM".into(), "xterm-256color".into()),
                ],
            })
            .await?;
        if code != 0 {
            tracing::debug!(code, tail, "tmux");
        }
        Ok(code)
    }

    /// The server (idempotent). It runs in the foreground (`tmux -D`) as a launcher process of
    /// its own, so it outlives the one-shot client commands; only `agent` connects to it (an
    /// operator's client runs as `agent` too: the server can never act as the operator).
    ///
    /// # Errors
    /// tmux could not be started.
    pub async fn ensure_server(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.socket.parent() {
            let _ = std::fs::create_dir_all(parent);
            // `agent` creates the socket here (group `agentsock`; no setgid bit: the supervisor's
            // unit refuses one, `RestrictSUIDSGID=yes`).
            #[cfg(unix)]
            crate::launcher::shared_with_harness(parent, 0o0770);
        }
        if self.socket.exists() && self.tmux(&["has-session", "-t", "base"]).await? == 0 {
            return Ok(());
        }
        let mut server = self.server.lock().await;
        if server.is_none() || !self.socket.exists() {
            let process = self
                .launcher
                .spawn(LaunchSpec {
                    name: "tmux_server".into(),
                    argv: vec![
                        self.tmux.display().to_string(),
                        "-S".into(),
                        self.socket.display().to_string(),
                        "-D".into(),
                    ],
                    cwd: std::env::temp_dir(),
                    env: vec![
                        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
                        ("TERM".into(), "xterm-256color".into()),
                    ],
                })
                .await?;
            *server = Some(process);
        }
        // A client started before the server's socket exists would start a server of its own.
        for _ in 0..100 {
            if self.socket.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        anyhow::ensure!(
            self.socket.exists(),
            "the tmux server did not open its socket"
        );
        if self.tmux(&["has-session", "-t", "base"]).await? != 0 {
            self.tmux(&["new-session", "-d", "-s", "base"]).await?;
        }
        Ok(())
    }

    /// A run's session: window 0 `watch`, window 1 a shell in the worktree. Idempotent: the run's
    /// start opens it in the background and an attach makes sure of it, one at a time.
    ///
    /// # Errors
    /// tmux refused.
    pub async fn open_run(&self, run_id: &str, workdir: &Path) -> anyhow::Result<()> {
        static OPENING: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        let _one_at_a_time = OPENING
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        self.ensure_server().await?;
        let name = session_name(run_id);
        if self.tmux(&["has-session", "-t", &name]).await? == 0 {
            return Ok(());
        }
        let dir = workdir.display().to_string();
        let watch = format!(
            "{} watch --socket {} {run_id}",
            self.agent_bin.display(),
            self.attach_socket.display()
        );
        // The session exists before anything runs in it, and keeps its windows when a command
        // ends (window 0's `watch` ends with its run).
        let code = self
            .tmux(&["new-session", "-d", "-s", &name, "-c", &dir])
            .await?;
        anyhow::ensure!(code == 0, "tmux new-session {name} exited {code}");
        self.tmux(&["set-option", "-t", &name, "remain-on-exit", "on"])
            .await?;
        self.tmux(&["new-window", "-d", "-t", &format!("{name}:1"), "-c", &dir])
            .await?;
        self.tmux(&["respawn-window", "-k", "-t", &format!("{name}:0"), &watch])
            .await?;
        Ok(())
    }

    /// Ends a run's session.
    pub async fn close_run(&self, run_id: &str) {
        let _ = self
            .tmux(&["kill-session", "-t", &session_name(run_id)])
            .await;
    }

    /// A recording's files (`<id>.out`, `<id>.timing`), created empty for the attach helper,
    /// which writes them with `script` as their owner (the supervisor's user). Each is a new file:
    /// one already there, or a link, is refused, never followed or emptied.
    ///
    /// # Errors
    /// The files cannot be created, or one is already there.
    pub fn new_recording(&self, session_id: &str) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&self.recordings)?;
        let base = self.recordings.join(session_id);
        for ext in ["out", "timing"] {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let file = options.open(base.with_extension(ext))?;
            // 0600 whatever the umask, on the file just made (not on a path).
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            drop(file);
        }
        Ok(base)
    }

    /// Opens window 2 with the interactive harness (`takeover`), with the run's environment. It
    /// starts once the headless run has exited (`takeover-exec` waits on the run's events), so
    /// two harnesses never write one session.
    ///
    /// # Errors
    /// tmux refused.
    pub async fn takeover_window(
        &self,
        run_id: &str,
        workdir: &Path,
        cmd: &[String],
        env: &[(String, String)],
    ) -> anyhow::Result<String> {
        let name = session_name(run_id);
        let target = format!("{name}:2");
        let mut args = vec![
            "new-window".to_owned(),
            "-t".to_owned(),
            target.clone(),
            "-c".to_owned(),
            workdir.display().to_string(),
        ];
        for (k, v) in env {
            args.push("-e".to_owned());
            args.push(format!("{k}={v}"));
        }
        args.extend([
            self.agent_bin.display().to_string(),
            "takeover-exec".to_owned(),
            "--socket".to_owned(),
            self.attach_socket.display().to_string(),
            run_id.to_owned(),
            "--".to_owned(),
        ]);
        args.extend(cmd.iter().cloned());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let code = self.tmux(&refs).await?;
        anyhow::ensure!(code == 0, "tmux new-window {target} exited {code}");
        Ok(target)
    }
}

/// Strips terminal control sequences from a byte stream fed in pieces (a sequence may straddle
/// two reads). Cursor positioning and screen clears become line breaks, so text drawn on
/// separate rows does not run together; everything else that is not printable is dropped.
#[derive(Debug, Default)]
struct Plain {
    state: Esc,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Esc {
    #[default]
    Text,
    /// After ESC.
    Escape,
    /// In `ESC [ …`.
    Csi,
    /// In `ESC ] …`, `ESC P …`, `ESC _ …`, `ESC ^ …` (ends with BEL or `ESC \`).
    String,
    /// `ESC` seen inside a string.
    StringEscape,
    /// `ESC (` and friends: one more character.
    Charset,
}

impl Plain {
    #[allow(
        clippy::match_same_arms,
        reason = "one arm per transition of the state machine"
    )]
    fn feed(&mut self, text: &str, out: &mut String) {
        for c in text.chars() {
            self.state = match (self.state, c) {
                (Esc::Text, '\u{1b}') => Esc::Escape,
                (Esc::Text, '\n') => {
                    out.push('\n');
                    Esc::Text
                }
                (Esc::Text, '\t') => {
                    out.push(' ');
                    Esc::Text
                }
                (Esc::Text, c) if c.is_control() => Esc::Text,
                (Esc::Text, c) => {
                    out.push(c);
                    Esc::Text
                }
                (Esc::Escape, '[') => Esc::Csi,
                (Esc::Escape, ']' | 'P' | '_' | '^') => Esc::String,
                (Esc::Escape, '(' | ')' | '*' | '+' | '#' | '%') => Esc::Charset,
                (Esc::Escape | Esc::Charset, _) => Esc::Text,
                (Esc::Csi, c) if ('\u{40}'..='\u{7e}').contains(&c) => {
                    if matches!(c, 'H' | 'f' | 'J') {
                        out.push('\n');
                    }
                    Esc::Text
                }
                (Esc::Csi, _) => Esc::Csi,
                (Esc::String, '\u{7}') => Esc::Text,
                (Esc::String, '\u{1b}') => Esc::StringEscape,
                (Esc::String, _) => Esc::String,
                (Esc::StringEscape, '\\') => Esc::Text,
                (Esc::StringEscape, _) => Esc::String,
            };
        }
    }
}

/// The longest line an event carries (a longer one is split).
const LINE_MAX: usize = 16 * 1024;

/// The most of a recording that is uploaded (its end; a long take-over with a redrawing screen can
/// write a lot).
pub const RECORDING_MAX: usize = 32 * 1024 * 1024;

/// A line followed, within this window, by one that starts with it is a redraw in progress (a
/// screen that echoes each key by drawing the whole input again): only the longer one is kept, so a
/// secret's prefixes never outlive the secret, which the patterns then catch whole.
const REDRAW_WINDOW: f64 = 2.0;

/// How many later lines are compared (another row may be drawn in between).
const REDRAW_LOOKAHEAD: usize = 8;

/// A `script` recording (`-O` output and its classic `-T` timing: `<delay> <bytes>` per write) as
/// asciicast v2: the header, then one `[t, "o", line]` event per line of plain text, each line
/// redacted whole (IA §2.5) — a secret typed or drawn one character at a time is still one line.
#[must_use]
pub fn cast_from_script(out: &[u8], timing: &str) -> String {
    let chunks: Vec<(f64, usize)> = timing
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect();
    let mut chunks = chunks;
    let mut skipped_time = 0.0_f64;
    let mut total: usize = chunks.iter().map(|c| c.1).sum();
    // Only the end of a very long recording is kept.
    while total > RECORDING_MAX && !chunks.is_empty() {
        let (delay, n) = chunks.remove(0);
        skipped_time += delay;
        total -= n;
    }
    // `script` may write its own header line first (and a footer last): the timed bytes follow
    // the header.
    let start = if out.starts_with(b"Script started") {
        out.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1)
    } else {
        0
    };
    let all_timed: usize = out.len().saturating_sub(start);
    let skip = all_timed.saturating_sub(total).min(all_timed);
    let from = (start + skip).min(out.len());
    let data = &out[from..(from + total).min(out.len())];
    let mut plain = Plain::default();
    let mut lines: Vec<(f64, String)> = Vec::new();
    let mut current = String::new();
    let mut since: Option<f64> = None;
    let (mut t, mut pos) = (skipped_time, 0usize);
    let mut pending: Vec<u8> = Vec::new();
    for (delay, n) in chunks {
        t += delay;
        let end = (pos + n).min(data.len());
        pending.extend_from_slice(&data[pos..end]);
        pos = end;
        // A UTF-8 character split across two writes waits for its rest.
        let valid = match std::str::from_utf8(&pending) {
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            _ => pending.len(),
        };
        let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
        pending.drain(..valid);
        let mut visible = String::new();
        plain.feed(&text, &mut visible);
        for c in visible.chars() {
            since.get_or_insert(t);
            if c == '\n' {
                if !current.trim().is_empty() {
                    lines.push((since.unwrap_or(t), std::mem::take(&mut current)));
                }
                current.clear();
                since = None;
            } else {
                current.push(c);
                if current.len() >= LINE_MAX {
                    lines.push((since.take().unwrap_or(t), std::mem::take(&mut current)));
                }
            }
        }
    }
    if !current.trim().is_empty() {
        lines.push((since.unwrap_or(t), current));
    }
    let lines: Vec<(f64, String)> = lines
        .iter()
        .enumerate()
        .filter(|(i, (at, line))| {
            let prefix = line.trim_end();
            !lines
                .iter()
                .skip(i + 1)
                .take(REDRAW_LOOKAHEAD)
                .take_while(|(later, _)| later - at <= REDRAW_WINDOW)
                .any(|(_, next)| next.len() > prefix.len() && next.starts_with(prefix))
        })
        .map(|(_, l)| l.clone())
        .collect();
    let header = serde_json::json!({
        "version": 2, "width": 200, "height": 50,
        "timestamp": time::OffsetDateTime::now_utc().unix_timestamp(),
        "env": { "TERM": "xterm-256color" }
    });
    let mut cast = format!("{header}\n");
    for (at, line) in lines {
        let event = serde_json::json!([
            (at * 1000.0).round() / 1000.0,
            "o",
            format!("{}\r\n", crate::redact::redact(&line))
        ]);
        cast.push_str(&event.to_string());
        cast.push('\n');
    }
    cast
}

/// A recording (`<base>.out`, `<base>.timing`), redacted and compressed for upload
/// (`.cast.zst`).
///
/// # Errors
/// The files cannot be read.
pub fn redacted_cast(base: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Read as _, Seek as _};
    // Only the end of a very long recording is read (and kept, `cast_from_script`).
    let mut file = std::fs::File::open(base.with_extension("out"))?;
    let len = file.metadata()?.len();
    let keep = u64::try_from(RECORDING_MAX + 4096).unwrap_or(u64::MAX);
    let mut out = Vec::new();
    if len > keep {
        file.seek(std::io::SeekFrom::Start(len - keep))?;
    }
    file.read_to_end(&mut out)?;
    let timing = std::fs::read_to_string(base.with_extension("timing"))?;
    let cast = cast_from_script(&out, &timing);
    Ok(ruzstd::encoding::compress_to_vec(
        cast.as_bytes(),
        ruzstd::encoding::CompressionLevel::Fastest,
    ))
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::{cast_from_script, plain_path, plain_user, session_name, valid_target};

    /// Sessions whose recordings go to a folder of their own, for one test.
    #[cfg(unix)]
    fn recording_in_scratch() -> (std::path::PathBuf, super::Sessions) {
        let dir = std::env::temp_dir().join(format!("ia-new-recording-{}", ulid::Ulid::new()));
        std::fs::create_dir(&dir).unwrap();
        let sessions = super::Sessions {
            launcher: std::sync::Arc::new(crate::launcher::DirectLauncher),
            socket: dir.join("tmux.sock"),
            agent_bin: "ever-instance-agent".into(),
            recordings: dir.join("recordings"),
            tmux: "tmux".into(),
            attach_socket: dir.join("attach.sock"),
            server: std::sync::Arc::default(),
        };
        (dir, sessions)
    }

    /// The supervisor makes each recording file new, 0600: a file already there, or a link (to a
    /// file or to nothing), is refused and left as it was, and nothing is written where it leads.
    #[cfg(unix)]
    #[test]
    fn a_recordings_files_are_new_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, sessions) = recording_in_scratch();
        let base = sessions.new_recording("ses_1").unwrap();
        assert_eq!(base, dir.join("recordings/ses_1"));
        for ext in ["out", "timing"] {
            let meta = std::fs::symlink_metadata(base.with_extension(ext)).unwrap();
            assert!(meta.file_type().is_file() && meta.len() == 0);
            assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        }

        // The same session again: what is there stays.
        std::fs::write(base.with_extension("out"), b"kept").unwrap();
        assert!(
            sessions.new_recording("ses_1").is_err(),
            "a file already there"
        );
        assert_eq!(std::fs::read(base.with_extension("out")).unwrap(), b"kept");

        // A link to a file elsewhere: refused, and the file is not emptied.
        let outside = dir.join("elsewhere");
        std::fs::write(&outside, b"kept").unwrap();
        let linked = dir.join("recordings/ses_2");
        std::os::unix::fs::symlink(&outside, linked.with_extension("out")).unwrap();
        assert!(sessions.new_recording("ses_2").is_err(), "a link to a file");
        assert_eq!(std::fs::read(&outside).unwrap(), b"kept");

        // A link to nothing yet: refused, and nothing is made where it leads.
        let nowhere = dir.join("nowhere");
        let dangling = dir.join("recordings/ses_3");
        std::os::unix::fs::symlink(&nowhere, dangling.with_extension("timing")).unwrap();
        assert!(
            sessions.new_recording("ses_3").is_err(),
            "a link to nothing"
        );
        assert!(std::fs::symlink_metadata(&nowhere).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_and_grants_are_checked() {
        assert_eq!(session_name("01JBXA4C7D8E9F0G1H2J3K4M5N"), "run-1h2j3k4m5n");
        assert!(valid_target("run-1h2j3k4m5n:1"));
        assert!(!valid_target("run-1h2j3k4m5n:3"));
        assert!(!valid_target("other:1"));
        assert!(!valid_target("run-x;id:1"));
        assert!(plain_path(std::path::Path::new(
            "/run/ever-instance-agent/tmux/agent.sock"
        )));
        assert!(!plain_path(std::path::Path::new("/tmp/a b")));
        assert!(!plain_path(std::path::Path::new("relative")));
        assert!(!plain_path(std::path::Path::new("/tmp/../etc")));
        assert!(plain_user("ever-agent") && plain_user("agent"));
        assert!(!plain_user("root;id") && !plain_user("") && !plain_user("Agent"));
    }

    /// A screen that redraws the whole input on each key (a TUI in window 2) writes every prefix
    /// of a secret: only the last, whole one is kept, and it is redacted.
    #[test]
    fn a_redrawn_input_line_keeps_no_prefix_of_a_secret() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let mut out = Vec::new();
        let mut timing = String::new();
        for i in 1..=token.len() {
            // cursor to the input row, the prompt and what is typed so far, then the status row
            let frame = format!("\x1b[20;1H> {}\x1b[K\x1b[50;1Hready", &token[..i]);
            let _ = writeln!(timing, "0.010 {}", frame.len());
            out.extend(frame.into_bytes());
        }
        let cast = cast_from_script(&out, &timing);
        assert!(!cast.contains("ghp_"), "{cast}");
        assert!(!cast.contains("> g\\r"), "no short prefix line: {cast}");
        assert!(cast.contains("[REDACTED]"), "{cast}");
    }

    /// IA §2.5: a token echoed one keystroke at a time, with cursor moves between the
    /// characters, is redacted as a whole.
    #[test]
    fn a_secret_typed_one_key_at_a_time_is_redacted() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let mut out = b"Script started on 2026-10-25 [COMMAND=\"tmux\"]\n".to_vec();
        let mut timing = String::new();
        let mut timed = Vec::new();
        timed.push(b"\x1b[?25l\x1b[1;1H$ export TOKEN=".to_vec());
        for c in token.bytes() {
            timed.push(vec![c]);
            timed.push(b"\x1b[K".to_vec());
        }
        timed.push(b"\r\nok\r\n".to_vec());
        for chunk in timed {
            let _ = writeln!(timing, "0.010 {}", chunk.len());
            out.extend(chunk);
        }
        let cast = cast_from_script(&out, &timing);
        let mut lines = cast.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["version"], 2);
        let events: Vec<serde_json::Value> =
            lines.map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(events.iter().all(|e| e[1] == "o"));
        let text: String = events
            .iter()
            .map(|e| e[2].as_str().unwrap().to_owned())
            .collect();
        assert!(!text.contains("ghp_"), "{text}");
        assert!(text.contains("[REDACTED]") && text.contains("ok"), "{text}");
        assert!(
            !text.contains("Script started"),
            "script's own header is not replayed"
        );
    }
}
