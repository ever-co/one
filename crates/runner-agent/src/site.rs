//! `ever-one site` — the entrypoint of a hosted site's container: fetch the immutable render the
//! platform points this environment at, unpack it, and run it.
//!
//! Environment (set by the hosting plugin, nothing else is inherited by the site):
//! - `EVER_RENDER_URL` — a short-lived signed URL of the render bundle (a tar.gz);
//! - `EVER_SITE_DIR` — where to unpack it (default `/site`);
//! - `EVER_SITE_COMMAND` — how the render starts (default `node server/index.mjs`);
//! - `PORT` — where it listens (default 3000), also given as `NITRO_PORT`.
//!
//! The site's own variables (declared secrets, `EVER_REVALIDATE_TOKEN`, `EVER_UI_TOKEN`) pass
//! through; `EVER_RENDER_URL` does not.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::{AgentError, io};

/// Downloads, unpacks and runs the site; returns its exit code.
///
/// # Errors
/// [`AgentError`] when the render cannot be fetched, unpacked or started.
pub async fn run(env: &BTreeMap<String, String>) -> Result<i32, AgentError> {
    let url = env
        .get("EVER_RENDER_URL")
        .filter(|u| !u.is_empty())
        .ok_or_else(|| AgentError::Config("EVER_RENDER_URL is required".into()))?;
    let dir = PathBuf::from(env.get("EVER_SITE_DIR").map_or("/site", String::as_str));
    let command = env
        .get("EVER_SITE_COMMAND")
        .cloned()
        .unwrap_or_else(|| "node server/index.mjs".into());
    let port = env.get("PORT").cloned().unwrap_or_else(|| "3000".into());

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(io)?;
    let mut last = String::new();
    let mut bytes = None;
    for attempt in 0..5_u32 {
        match http.get(url).send().await {
            Ok(r) if r.status().is_success() => {
                bytes = Some(r.bytes().await.map_err(io)?);
                break;
            }
            Ok(r) => last = format!("status {}", r.status()),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500 * 2_u64.pow(attempt))).await;
    }
    let bytes = bytes.ok_or_else(|| AgentError::Io(format!("fetching the render: {last}")))?;
    let target = dir.clone();
    tokio::task::spawn_blocking(move || -> Result<(), AgentError> {
        std::fs::create_dir_all(&target).map_err(io)?;
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        archive.set_preserve_permissions(false);
        archive.unpack(&target).map_err(io)
    })
    .await
    .map_err(io)??;

    let mut parts = command.split_whitespace();
    let program = parts.next().unwrap_or("node");
    let site_env: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| k.as_str() != "EVER_RENDER_URL" && !k.starts_with("ONE_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    tracing::info!(%program, dir = %dir.display(), "starting the site");
    let status = tokio::process::Command::new(program)
        .args(parts)
        .current_dir(&dir)
        .env_clear()
        .envs(&site_env)
        .env("PORT", &port)
        .env("NITRO_PORT", &port)
        .env("HOST", "0.0.0.0")
        .env("NITRO_HOST", "0.0.0.0")
        .env("NODE_ENV", "production")
        .status()
        .await
        .map_err(|e| AgentError::Io(format!("could not start `{program}`: {e}")))?;
    Ok(status.code().unwrap_or(1))
}
