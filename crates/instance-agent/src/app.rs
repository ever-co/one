//! `run`: wires the process (IA §2.1) — the state database, the identity and its renewal, the relay,
//! bao-edge, the release, the link, the supervisor, the meter replay, the local sockets and the
//! metrics endpoint.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::Context as _;
use ever_one_instance_proto::routes::RuntimeKind;
use tokio::sync::{Notify, mpsc, watch};

use crate::adapters::RuntimeAdapter;
use crate::config::Config;
use crate::health::Metrics;
use crate::identity::{IdentityFiles, MtlsClient};
use crate::launcher::Launcher;
use crate::link::{HelloState, LinkSettings};
use crate::relay::Relay;
use crate::release::Release;
use crate::renew::{RenewEvent, Renewal};
use crate::secrets::{BaoEdge, BaoTiming, McpLeases};
use crate::store::Store;
use crate::supervisor::{Deps, Hooks, Input, RunRegistry, Supervisor, SupervisorHandle};

/// How to run.
pub struct RunOptions {
    /// The configuration.
    pub config: Config,
    /// Extra trust for the controller and Ever One (tests, private CAs); else `identity.server_ca`.
    pub server_ca: Option<PathBuf>,
    /// The image's release-signing key.
    pub release_key: PathBuf,
    /// The controller's enrollment-response key (verifies `config.update`).
    pub enroll_key: PathBuf,
    /// The adapters this process offers.
    pub adapters: HashMap<RuntimeKind, Arc<dyn RuntimeAdapter>>,
    /// The runtime when the release names none (tests).
    pub runtime: Option<RuntimeKind>,
    /// The launcher.
    pub launcher: Arc<dyn Launcher>,
    /// Bind `mcp.sock` and `hook.sock` (unix) for these uids (empty: any).
    pub ipc_uids: Option<Vec<u32>>,
    /// Serve `/metrics`.
    pub metrics: bool,
    /// The supervisor tick.
    pub tick: Duration,
    /// bao-edge timing.
    pub bao_timing: BaoTiming,
    /// `log_level`.
    pub log_level: Option<crate::supervisor::LogLevelHook>,
    /// Operator sessions (tmux through the launcher).
    pub sessions: Option<Arc<crate::sessions::Sessions>>,
    /// Who may use `attach.sock` (unix; `None`: not served).
    pub attach_roles: Option<crate::ipc::AttachRoles>,
    /// This binary, for the workspace export and restore workers that run as the harness user
    /// (spec 019 decision 44); `None` packs and unpacks in this process (tests).
    pub workspace_exe: Option<PathBuf>,
}

/// A running agent.
pub struct Running {
    /// The supervisor.
    pub handle: SupervisorHandle,
    /// Where the relay listens.
    pub relay_addr: std::net::SocketAddr,
    /// Where `/metrics` listens.
    pub metrics_addr: Option<std::net::SocketAddr>,
    /// The metrics.
    pub metrics: Arc<Metrics>,
    /// The installed release.
    pub release: Option<String>,
    /// The runtime.
    pub runtime: RuntimeKind,
    /// The state database.
    pub store: Store,
    shutdown: watch::Sender<bool>,
    supervisor: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running")
            .field("relay_addr", &self.relay_addr)
            .finish_non_exhaustive()
    }
}

impl Running {
    /// Stops cleanly: runs stopped, the last meter event written, the bao-edge token revoked.
    pub async fn stop(self) {
        self.handle.shutdown().await;
        let _ = self.shutdown.send(true);
        let _ = self.supervisor.await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn runtime_of(name: &str) -> Option<RuntimeKind> {
    serde_json::from_value(serde_json::Value::String(name.to_owned())).ok()
}

/// The anonymous client a bundle URL is fetched with (presigned object-store URLs).
fn bundle_client(extra: Option<&std::path::Path>) -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .use_preconfigured_tls(crate::identity::anonymous_tls(extra)?)
        .timeout(Duration::from_secs(600))
        .build()
        .context("the download client")
}

/// The anonymous client exports and restores reach the object store with (presigned URLs, no
/// credentials). It follows no redirect: a URL is good for the store that signed it and is shown to
/// no other host. No overall deadline: a part has its own, a download stalls on its own clock
/// (`crate::export`).
pub(crate) fn archive_client(extra: Option<&std::path::Path>) -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .use_preconfigured_tls(crate::identity::anonymous_tls(extra)?)
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("the archive client")
}

/// Starts everything.
///
/// # Errors
/// The state database, the identity or a listener cannot be set up.
#[allow(clippy::too_many_lines, reason = "the process's parts, wired in order")]
pub async fn start(opts: RunOptions) -> anyhow::Result<Running> {
    let config = opts.config.clone();
    let extra = opts
        .server_ca
        .clone()
        .or_else(|| config.identity.server_ca.clone());
    let store = Store::open(&config.paths.state_db).await?;
    let files = IdentityFiles::in_dir(&config.identity.dir);
    crate::identity::finish_swap(&files).context("finish a renewal")?;
    let http = MtlsClient::new(&files, extra.as_deref()).context("the instance identity")?;
    let metrics = Metrics::new();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // The relay.
    let (relay_tx, mut relay_rx) = mpsc::channel(256);
    let relay = Relay::new(
        &config.endpoints.llm_url,
        &config.instance_id,
        http.clone(),
        relay_tx,
    );
    let relay_listen = config
        .relay
        .listen
        .first()
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:8787".into());
    let relay_addr = crate::relay::serve(relay.clone(), &relay_listen).await?;

    // The release (decision 31): the image's key only.
    let started = std::time::Instant::now();
    let installer = {
        let releases = config.paths.releases.clone();
        let key = opts.release_key.clone();
        let extra = extra.clone();
        Arc::new(move |pin: crate::config::ReleaseConfig| {
            let releases = releases.clone();
            let key = key.clone();
            let extra = extra.clone();
            Box::pin(async move {
                let client = bundle_client(extra.as_deref())?;
                crate::release::install(&pin, &releases, &key, &client).await
            }) as futures_util::future::BoxFuture<'static, anyhow::Result<Release>>
        })
    };
    let mut install_error = None;
    let release = if config.release.agent_slug.is_empty() || config.release.bundle_url.is_empty() {
        None
    } else {
        match installer(config.release.clone()).await {
            Ok(r) => Some(r),
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "release install failed");
                install_error = Some(format!("{error:#}"));
                None
            }
        }
    };
    let install_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
    // A caller's choice (tests, the container e2e, `--scripted`) wins over the release's.
    let runtime = opts
        .runtime
        .or_else(|| {
            release
                .as_ref()
                .and_then(|r| runtime_of(&r.default_runtime))
        })
        .or_else(|| runtime_of(&config.release.runtime))
        .unwrap_or(RuntimeKind::ClaudeCode);
    if let Some(r) = &release {
        let budget = if r.hour_budget_usd_micros > 0 {
            r.hour_budget_usd_micros
        } else {
            config.policy.hour_budget_usd_micros
        };
        relay.set_budget(budget, r.warn_ratio.unwrap_or(config.policy.warn_ratio));
    } else {
        relay.set_budget(
            config.policy.hour_budget_usd_micros,
            config.policy.warn_ratio,
        );
    }

    // Secrets.
    let leases = McpLeases::new(&config.endpoints.api_url, http.clone());
    let (secrets_tx, mut secrets_rx) = mpsc::channel(32);
    let relogin = Arc::new(Notify::new());
    let secrets_required = !config.endpoints.bao_url.is_empty();
    if secrets_required {
        let bao = BaoEdge::new(&config.endpoints.bao_url, &config.instance_id, http.clone());
        tokio::spawn(crate::secrets::bao_loop(
            bao,
            relay.clone(),
            secrets_tx,
            relogin.clone(),
            shutdown_rx.clone(),
            opts.bao_timing,
        ));
    }

    // Renewal.
    let (rotate_tx, rotate_rx) = mpsc::channel(4);
    let (renew_tx, mut renew_rx) = mpsc::channel(8);
    tokio::spawn(crate::renew::renew_loop(
        Renewal {
            files: files.clone(),
            instance_id: config.instance_id.clone(),
            api_url: config.endpoints.api_url.clone(),
            fraction: config.identity.renew_at_fraction,
            extra: extra.clone(),
        },
        http.clone(),
        rotate_rx,
        renew_tx,
        shutdown_rx.clone(),
    ));

    // The link.
    let boot_id = ulid::Ulid::new().to_string();
    let (hello_tx, hello_rx) = watch::channel(HelloState {
        release: release.as_ref().map(|r| r.label.clone()),
        state: ever_one_instance_proto::routes::InstanceState::Ready,
        last_down_id: None,
    });
    let (link_tx, mut link_rx) = mpsc::channel(256);
    let tls = {
        let files = files.clone();
        let extra = extra.clone();
        Arc::new(move || crate::identity::mtls(&files, extra.as_deref()))
            as Arc<dyn Fn() -> anyhow::Result<rustls::ClientConfig> + Send + Sync>
    };
    let link = crate::link::spawn(
        LinkSettings {
            url: config.endpoints.link_url.clone(),
            instance_id: config.instance_id.clone(),
            boot_id: boot_id.clone(),
            backoff_max: Duration::from_secs(config.link.reconnect_backoff_max_secs.max(1)),
        },
        tls,
        store.clone(),
        hello_rx,
        link_tx,
    );

    // The supervisor.
    let meter_wake = Arc::new(Notify::new());
    let rejected = Arc::new(AtomicU64::new(0));
    let runs = Arc::new(RunRegistry::default());
    let enroll_key = crate::enroll::load_ed25519_public(&opts.enroll_key).ok();
    let release_label = release.as_ref().map(|r| r.label.clone());
    let worker = match &opts.workspace_exe {
        Some(exe) => crate::export::Worker::Launched {
            launcher: opts.launcher.clone(),
            exe: exe.clone(),
        },
        None => crate::export::Worker::InProcess,
    };
    let (mut supervisor, handle, rx) = Supervisor::new(Deps {
        config: config.clone(),
        store: store.clone(),
        link,
        hello: hello_tx,
        adapters: opts.adapters,
        runtime,
        release: release.clone(),
        relay: relay.clone(),
        leases: Some(leases),
        launcher: opts.launcher,
        enroll_key,
        secrets_required,
        meter_wake: meter_wake.clone(),
        meter_rejected: rejected.clone(),
        metrics: metrics.clone(),
        runs: runs.clone(),
        hooks: Hooks {
            rotate: Some(rotate_tx),
            bao_relogin: Some(relogin),
            log_level: opts.log_level,
            install: Some(installer),
        },
        sessions: opts.sessions.clone(),
        uploader: Some(Arc::new(crate::sessions::ControllerUploader {
            client: http.clone(),
            api_url: config.endpoints.api_url.clone(),
        })),
        archive: Some(Arc::new(crate::export::Archive::new(
            archive_client(extra.as_deref())?,
            &config.paths,
            worker,
        ))),
        tick: opts.tick,
        time_scale: 1,
        boot_id,
    })
    .await?;
    if let Some(r) = &release {
        supervisor.install_adapters(r).await;
        let mut durations = BTreeMap::new();
        durations.insert("install_ms".to_owned(), install_ms);
        supervisor.send_ready(durations).await?;
    }
    let sender = supervisor.sender();
    let supervisor_task = tokio::spawn(supervisor.run(rx));
    if let Some(error) = install_error {
        sender
            .send(Input::Alert {
                code: "release.install_failed".into(),
                detail: serde_json::json!({ "error": error }),
            })
            .await
            .ok();
    }

    // Forwarders.
    {
        let tx = sender.clone();
        tokio::spawn(async move {
            while let Some(e) = link_rx.recv().await {
                if tx.send(Input::Link(e)).await.is_err() {
                    break;
                }
            }
        });
        let tx = sender.clone();
        tokio::spawn(async move {
            while let Some(e) = relay_rx.recv().await {
                if tx.send(Input::Relay(e)).await.is_err() {
                    break;
                }
            }
        });
        let tx = sender.clone();
        tokio::spawn(async move {
            while let Some(e) = secrets_rx.recv().await {
                if tx.send(Input::Secrets(e)).await.is_err() {
                    break;
                }
            }
        });
        let tx = sender.clone();
        tokio::spawn(async move {
            while let Some(e) = renew_rx.recv().await {
                if let RenewEvent::Expiring { hours_left } = e
                    && tx
                        .send(Input::Alert {
                            code: "cert.expiring".into(),
                            detail: serde_json::json!({ "hours_left": hours_left }),
                        })
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
    }

    // The meter replay.
    tokio::spawn(crate::meter::replay_loop(
        store.clone(),
        http.clone(),
        config.endpoints.api_url.clone(),
        meter_wake,
        rejected,
    ));

    // Local sockets.
    #[cfg(unix)]
    if let Some(uids) = opts.ipc_uids {
        let run_dir = &config.paths.run_dir;
        // The peer's uid is checked on every connection; the modes only keep others out sooner.
        crate::ipc::serve(
            &run_dir.join("mcp.sock"),
            0o666,
            uids.clone(),
            handle.clone(),
            runs.clone(),
        )
        .await?;
        crate::ipc::serve(
            &run_dir.join("hook.sock"),
            0o660,
            uids,
            handle.clone(),
            runs.clone(),
        )
        .await?;
        if let Some(roles) = opts.attach_roles.clone() {
            crate::ipc::serve_attach(&run_dir.join("attach.sock"), roles, handle.clone()).await?;
        }
    }
    #[cfg(not(unix))]
    let _ = (opts.ipc_uids, opts.attach_roles, runs);

    // Metrics.
    let metrics_addr = if opts.metrics {
        let listen = config
            .metrics
            .listen
            .first()
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:9469".into());
        Some(crate::health::serve(metrics.clone(), &listen).await?)
    } else {
        None
    };

    tracing::info!(
        instance = %config.instance_id,
        release = release_label.as_deref().unwrap_or("none"),
        runtime = %crate::supervisor::runtime_name(runtime),
        adapters = ?config.adapters.enabled,
        "ever-instance-agent: running (v0)"
    );
    Ok(Running {
        handle,
        relay_addr,
        metrics_addr,
        metrics,
        release: release_label,
        runtime,
        store,
        shutdown: shutdown_tx,
        supervisor: supervisor_task,
    })
}
