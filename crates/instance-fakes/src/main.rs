//! `ever-one-instance-fakes`: the fake controller, inference gateway and bao-edge as one process,
//! for the container e2e (spec 016 decision 33). Loopback only, with a plain-HTTP admin API on
//! loopback that injects down frames and reads back what the fakes received. A test double, never a
//! service.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use clap::Parser;
use ever_one_instance_fakes::{Fakes, FakesOptions, TokenSpec};
use ever_one_instance_proto::link::{Body, ConfigUpdate};

#[derive(Debug, Parser)]
#[command(
    name = "ever-one-instance-fakes",
    version,
    about = "Runtime API, inference gateway and bao-edge doubles for the agent runtime (spec 016)"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Starts the three fakes and the admin API; writes `<state-dir>/fakes.json`.
    Serve {
        /// Where `fakes.json`, `ca.pem` and the public keys go.
        #[arg(long)]
        state_dir: PathBuf,
        /// The admin API's address (loopback only).
        #[arg(long, default_value = "127.0.0.1:0")]
        admin: String,
    },
}

#[derive(serde::Deserialize)]
struct TokenBody {
    instance_id: String,
    #[serde(default)]
    machine_id: Option<String>,
    #[serde(default)]
    image_version: Option<String>,
}

#[derive(serde::Deserialize)]
struct ReleaseBody {
    slug: String,
    version: String,
    /// path → base64 contents.
    files: BTreeMap<String, String>,
}

fn bad(error: &anyhow::Error) -> Response {
    (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response()
}

#[allow(
    clippy::too_many_lines,
    reason = "one route per admin call, in one table"
)]
fn admin_router(fakes: Fakes) -> Router {
    Router::new()
        .route(
            "/_admin/token",
            post(
                |State(f): State<Fakes>, Json(b): Json<TokenBody>| async move {
                    let token = f.controller.issue_token(TokenSpec {
                        instance_id: b.instance_id,
                        machine_id: b.machine_id,
                        image_version: b.image_version,
                    });
                    Json(serde_json::json!({ "token": token }))
                },
            ),
        )
        .route(
            "/_admin/down",
            post(
                |State(f): State<Fakes>, Json(body): Json<Body>| async move {
                    Json(serde_json::json!({ "id": f.controller.send_down(body) }))
                },
            ),
        )
        .route(
            "/_admin/config-update",
            post(
                |State(f): State<Fakes>, Json(update): Json<ConfigUpdate>| async move {
                    let signed = f.controller.signed_config_update(update);
                    let id = f.controller.send_down(Body::ConfigUpdate(Box::new(signed)));
                    Json(serde_json::json!({ "id": id }))
                },
            ),
        )
        .route(
            "/_admin/release",
            post(
                |State(f): State<Fakes>, Json(b): Json<ReleaseBody>| async move {
                    let decoded: Result<Vec<(String, Vec<u8>)>, _> = b
                        .files
                        .iter()
                        .map(|(path, data)| {
                            base64::engine::general_purpose::STANDARD
                                .decode(data)
                                .map(|bytes| (path.clone(), bytes))
                        })
                        .collect();
                    let files = match decoded {
                        Ok(files) => files,
                        Err(error) => {
                            return bad(&anyhow::anyhow!("a file is not base64: {error}"));
                        }
                    };
                    let refs: Vec<(&str, &[u8])> = files
                        .iter()
                        .map(|(p, c)| (p.as_str(), c.as_slice()))
                        .collect();
                    match f.controller.publish_bundle(&refs, &b.slug, &b.version) {
                        Ok(pin) => {
                            f.controller.set_release(pin.clone());
                            Json(pin).into_response()
                        }
                        Err(error) => bad(&error),
                    }
                },
            ),
        )
        .route(
            "/_admin/frames",
            get(|State(f): State<Fakes>| async move { Json(f.controller.up_frames()) }),
        )
        .route(
            "/_admin/meter",
            get(|State(f): State<Fakes>| async move { Json(f.controller.meter_events()) }),
        )
        .route(
            "/_admin/uploads",
            get(|State(f): State<Fakes>| async move {
                let list: Vec<serde_json::Value> = f
                    .controller
                    .uploads()
                    .into_iter()
                    .map(|(req, bytes)| {
                        serde_json::json!({
                            "kind": req.kind,
                            "content_type": req.content_type,
                            "bytes": req.bytes,
                            "sha256": req.sha256,
                            "task_id": req.task_id,
                            "received": bytes.len(),
                        })
                    })
                    .collect();
                Json(list)
            }),
        )
        .route(
            "/_admin/gateway-requests",
            get(|State(f): State<Fakes>| async move {
                // Artefacts may be attached to a PR: the bearer is redacted here.
                let list: Vec<serde_json::Value> = f
                    .gateway
                    .requests()
                    .into_iter()
                    .map(|mut r| {
                        if r.headers.contains_key("authorization") {
                            r.headers
                                .insert("authorization".to_owned(), "Bearer <redacted>".to_owned());
                        }
                        serde_json::json!({ "path": r.path, "headers": r.headers, "body": r.body })
                    })
                    .collect();
                Json(list)
            }),
        )
        .route(
            "/_admin/disconnect",
            post(|State(f): State<Fakes>| async move {
                f.controller.disconnect();
                StatusCode::NO_CONTENT
            }),
        )
        .with_state(fakes)
}

fn write(dir: &Path, name: &str, contents: &str) -> anyhow::Result<PathBuf> {
    let path = dir.join(name);
    std::fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

fn loopback(addr: &str) -> bool {
    addr.starts_with("127.") || addr.starts_with("localhost:") || addr.starts_with("[::1]")
}

async fn serve(state_dir: &Path, admin: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        loopback(admin),
        "the admin API binds loopback only: these are test doubles"
    );
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("create {}", state_dir.display()))?;
    let fakes = Fakes::start(FakesOptions::default()).await?;
    let listener = tokio::net::TcpListener::bind(admin)
        .await
        .with_context(|| format!("bind {admin}"))?;
    let admin_url = format!("http://{}", listener.local_addr()?);
    let ca_pem_path = write(state_dir, "ca.pem", &fakes.ca.ca_pem())?;
    let enroll_key_path = write(
        state_dir,
        "enrollment-response.pub",
        &fakes.controller.enroll_public_key_pem(),
    )?;
    let release_key_path = write(
        state_dir,
        "release-signing.pub",
        &fakes.controller.release_public_key_pem(),
    )?;
    let manifest = serde_json::json!({
        "controller_url": fakes.controller.url(),
        "link_url": fakes.controller.link_url(),
        "llm_url": fakes.gateway.url(),
        "bao_url": fakes.bao.url(),
        "admin_url": admin_url,
        "ca_pem_path": ca_pem_path,
        "enroll_key_path": enroll_key_path,
        "release_key_path": release_key_path,
    });
    write(
        state_dir,
        "fakes.json",
        &serde_json::to_string_pretty(&manifest)?,
    )?;
    tracing::info!(
        controller = %fakes.controller.url(),
        gateway = %fakes.gateway.url(),
        bao = %fakes.bao.url(),
        admin = %admin_url,
        manifest = %state_dir.join("fakes.json").display(),
        "instance fakes up (test doubles)"
    );
    axum::serve(listener, admin_router(fakes))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("the admin API")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    match Args::parse().command {
        Command::Serve { state_dir, admin } => serve(&state_dir, &admin).await,
    }
}
