//! Running sites: one process per host, started on first request from the environment's active
//! render, swapped when the environment is re-pointed.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_logs_api::{Level, LogEntry, Provenance, Source};
use serde_json::json;
use time::OffsetDateTime;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::Mutex;

use crate::Deps;

struct Running {
    render_id: String,
    port: u16,
    child: tokio::process::Child,
    /// What `/__ever/revalidate` accepts, given to the process by name.
    revalidate_token: String,
    /// The framework UI's session token, never sent to a browser.
    ui_token: String,
}

fn token() -> String {
    let bytes: [u8; 24] = rand::random();
    hex::encode(bytes)
}

/// One host's process, behind its own lock: starting one site never blocks another.
type Slot = Arc<Mutex<Option<Running>>>;

/// The process table.
#[derive(Clone, Default)]
pub(crate) struct Sites {
    inner: Arc<std::sync::Mutex<HashMap<String, Slot>>>,
    port: Arc<OnceLock<u16>>,
}

fn upstream(message: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "hosting-local".into(),
        message: message.to_string(),
    }
}

/// What a site process inherits from this one.
pub(crate) const PASS_ENV: [&str; 7] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "LANG",
];

/// The variables a site process starts with besides its own `PORT` and declared secrets.
fn base_env() -> BTreeMap<String, String> {
    PASS_ENV
        .iter()
        .filter_map(|k| {
            ever_one_plugin_api::env::var(&crate::MANIFEST, k)
                .ok()
                .map(|v| ((*k).to_owned(), v))
        })
        .collect()
}

fn free_port() -> Result<u16, OneError> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(upstream)?;
    Ok(listener.local_addr().map_err(upstream)?.port())
}

/// Unpacks a gzip tar into `dest`; entries that would escape it are refused by `tar`.
fn unpack(bytes: &[u8], dest: &Path) -> Result<(), OneError> {
    std::fs::create_dir_all(dest).map_err(upstream)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    archive.set_preserve_permissions(false);
    archive.unpack(dest).map_err(upstream)
}

impl Sites {
    /// Stops every running site (shutdown): a site's process must not outlive the server, and on
    /// Windows its output pipes would hold the runtime open.
    pub(crate) async fn stop_all(&self) {
        let slots: Vec<Slot> = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for slot in slots {
            if let Some(mut running) = slot.lock().await.take() {
                let _ = running.child.kill().await;
            }
        }
    }

    pub(crate) fn port(&self) -> Option<u16> {
        self.port.get().copied()
    }

    pub(crate) fn set_port(&self, port: u16) {
        let _ = self.port.set(port);
    }

    fn slot(&self, host: &str) -> Slot {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(host.to_owned())
            .or_default()
            .clone()
    }

    /// The tokens of the running site for `host` (after [`Sites::ensure`]).
    pub(crate) async fn tokens(&self, host: &str) -> Option<(u16, String, String)> {
        let slot = self.slot(host);
        let guard = slot.lock().await;
        guard
            .as_ref()
            .map(|r| (r.port, r.revalidate_token.clone(), r.ui_token.clone()))
    }

    /// The port the site for `host` answers on, starting (or swapping) its process as needed;
    /// `None` when no site is deployed under that host.
    #[allow(
        clippy::too_many_lines,
        reason = "one linear start: lookup, extract, env, spawn, wait for the port"
    )]
    pub(crate) async fn ensure(&self, deps: &Deps, host: &str) -> Result<Option<u16>, OneError> {
        let Some((project_id, env, render, artifact, env_names)) =
            crate::active(&deps.pool, host).await?
        else {
            return Ok(None);
        };
        let slot = self.slot(host);
        let mut current = slot.lock().await;
        if let Some(r) = current.as_mut()
            && r.render_id == render
            && matches!(r.child.try_wait(), Ok(None))
        {
            return Ok(Some(r.port));
        }
        if let Some(mut old) = current.take() {
            let _ = old.child.kill().await;
        }
        let dir = PathBuf::from(&deps.settings.data_dir).join(&render);
        if !dir.exists() {
            let store = deps
                .storages
                .pick(crate::MANIFEST.storage, None)
                .ok_or_else(|| OneError::NotConfigured("no file storage is configured".into()))?;
            let (bytes, _) = store
                .get(&artifact)
                .await?
                .ok_or_else(|| upstream(format!("the render {render} is missing from storage")))?;
            let target = dir.clone();
            tokio::task::spawn_blocking(move || unpack(&bytes, &target))
                .await
                .map_err(upstream)??;
        }
        let project = deps.projects.by_id(&project_id).await?;
        let mut env_map = base_env();
        let wanted: BTreeMap<String, String> =
            serde_json::from_value(env_names).unwrap_or_default();
        if !wanted.is_empty() {
            let names: Vec<String> = wanted.values().cloned().collect();
            match deps
                .secrets
                .env_for(project.workspace, Some(&project), &env, &names)
                .await
            {
                Ok(values) => {
                    for (var, secret) in &wanted {
                        if let Some(v) = values.get(secret) {
                            env_map.insert(var.clone(), v.expose().to_owned());
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, %host, "hosting-local: secrets not injected"),
            }
        }
        let port = free_port()?;
        let (revalidate_token, ui_token) = (token(), token());
        let mut command = deps.settings.run_command.split_whitespace();
        let program = command.next().unwrap_or("node");
        let mut child = tokio::process::Command::new(program)
            .args(command)
            .current_dir(&dir)
            .env_clear()
            .envs(&env_map)
            .env("PORT", port.to_string())
            .env("NITRO_PORT", port.to_string())
            .env("HOST", "127.0.0.1")
            .env("NITRO_HOST", "127.0.0.1")
            .env("NODE_ENV", "production")
            .env("EVER_ENV", &env)
            .env("EVER_REVALIDATE_TOKEN", &revalidate_token)
            .env("EVER_UI_TOKEN", &ui_token)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| upstream(format!("could not start the site: {e}")))?;
        pump_logs(deps, &mut child, &project, &env, &render);
        // Ready when the port answers (or failed when the process exits first).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(upstream(format!(
                    "the site exited ({status}) before listening"
                )));
            }
            if tokio::time::Instant::now() > deadline {
                let _ = child.kill().await;
                return Err(upstream("the site did not start listening within 30 s"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        *current = Some(Running {
            render_id: render,
            port,
            child,
            revalidate_token,
            ui_token,
        });
        Ok(Some(port))
    }
}

/// The site's output becomes `runtime` log records of its project.
fn pump_logs(
    deps: &Deps,
    child: &mut tokio::process::Child,
    project: &ever_one_project_registry_api::ProjectRef,
    env: &str,
    render: &str,
) {
    let streams: Vec<(Level, Box<dyn tokio::io::AsyncRead + Unpin + Send>)> = [
        child.stdout.take().map(|s| {
            (
                Level::Info,
                Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            )
        }),
        child.stderr.take().map(|s| {
            (
                Level::Warn,
                Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            )
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    for (level, stream) in streams {
        let logs = deps.logs.clone();
        let project = project.clone();
        let env = env.to_owned();
        let render = render.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let entry = LogEntry {
                    hosting: ever_one_logs_api::Hosting::default(),
                    id: None,
                    request_id: String::new(),
                    route: String::new(),
                    tier: String::new(),
                    cache_hit: false,
                    provenance: Provenance::default(),
                    timestamp: OffsetDateTime::now_utc(),
                    level,
                    source: Source::Runtime,
                    deployment_id: None,
                    env: Some(env.clone()),
                    message: Some(line),
                    attributes: Some(BTreeMap::from([("render".to_owned(), json!(render))])),
                    replay: None,
                    degradation: None,
                };
                let _ = logs.write(project.workspace, &project, vec![entry]).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn renders_unpack_inside_their_directory() {
        let src = std::env::temp_dir().join(format!("one-site-src-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(src.join("server")).unwrap();
        std::fs::write(src.join("server/index.mjs"), b"// site").unwrap();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        tar.append_dir_all(".", &src).unwrap();
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        let dest = std::env::temp_dir().join(format!("one-site-dst-{}", ulid::Ulid::new()));
        super::unpack(&bytes, &dest).unwrap();
        assert!(dest.join("server/index.mjs").exists());
        let _ = std::fs::remove_dir_all(src);
        let _ = std::fs::remove_dir_all(dest);
    }
}
