//! Foreground loopback host for verified static assets. No archive member becomes a disk path.
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Verified, output};

struct Site {
    authority: String,
    files: BTreeMap<String, Bytes>,
    index_fallback: bool,
}

impl Site {
    fn lookup(&self, path: &str) -> Option<(StatusCode, &'static str, Bytes)> {
        let path = path.strip_prefix('/')?;
        if path.contains('\\')
            || path.split('/').any(|p| matches!(p, "." | ".."))
            || path.starts_with('/')
        {
            return None;
        }
        let file = if path.is_empty() || path.ends_with('/') {
            format!("{path}index.html")
        } else {
            path.to_owned()
        };
        if let Some(bytes) = self.files.get(&file) {
            return Some((
                StatusCode::OK,
                ever_app_package::media_type_of(&file),
                bytes.clone(),
            ));
        }
        let (status, fallback) = if self.index_fallback {
            (StatusCode::OK, "index.html")
        } else {
            (StatusCode::NOT_FOUND, "404.html")
        };
        Some((
            status,
            ever_app_package::media_type_of(fallback),
            self.files.get(fallback)?.clone(),
        ))
    }
}

async fn serve(State(site): State<Arc<Site>>, headers: HeaderMap, uri: Uri) -> Response {
    if headers.get(header::HOST).and_then(|h| h.to_str().ok()) != Some(site.authority.as_str())
        || uri
            .authority()
            .is_some_and(|a| a.as_str() != site.authority)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some((status, kind, bytes)) = site.lookup(uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (status, [
        ("content-type", kind),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-resource-policy", "same-origin"),
        ("cache-control", "no-store"),
        ("content-security-policy", "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; object-src 'none'; form-action 'self'; worker-src 'none'; img-src 'self' data:; style-src 'self' 'unsafe-inline'"),
    ], bytes).into_response()
}

fn persist(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", hex::encode(Sha256::digest(bytes))));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                super::read_file(&path, bytes.len())? == bytes,
                "the saved release is damaged"
            );
        }
        Err(e) => return Err(e.into()),
    }
    Ok(path)
}

pub(super) async fn install(
    dir: PathBuf,
    app: Verified,
    bytes: &[u8],
    mut report: Value,
    json: bool,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    // Each run gets a fresh origin, even if the OS reuses a port. A browser resolves
    // *.localhost on loopback. A bare IP, foreign Host or guessed origin cannot read a file.
    let nonce = Sha256::digest(ever_one_crypto::random_key()?);
    let authority = format!(
        "app-{:.40}.localhost:{}",
        hex::encode(nonce),
        listener.local_addr()?.port()
    );
    let runtime = &app.spec["runtime"];
    let selected = runtime
        .get("alternatives")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|r| r["form"] == "static"))
        .unwrap_or(runtime);
    let site = Site {
        authority: authority.clone(),
        files: app.assets,
        index_fallback: selected["static"]["notFound"] == "index",
    };
    let router = Router::new()
        .fallback(get(serve))
        .with_state(Arc::new(site));
    report["releaseFile"] = json!(persist(&dir, bytes)?);
    report["url"] = json!(format!("http://{authority}/"));
    report["status"] = json!("serving");
    output(json, &report)?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
