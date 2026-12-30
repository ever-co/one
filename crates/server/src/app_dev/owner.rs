//! The folder supplies no authority. A private profile record and a live OS lock
//! must agree with the folder before the terminal contacts a loopback port.
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use tokio::sync::watch;

#[cfg(unix)]
mod local;

#[cfg(unix)]
pub(super) fn idle(root: &Path) -> Result<Option<std::fs::File>> {
    let (record, busy, _) = local::profile_record(root, true)?;
    Ok((!busy).then_some(record))
}

#[cfg(unix)]
pub(super) async fn running(root: &Path, name: &str, form: &str) -> Result<(u16, Value)> {
    local::running(root, name, form).await
}

/// Held by the foreground command until its gateway has drained.
pub(super) struct Owner {
    #[cfg(unix)]
    files: local::Files,
    #[cfg(unix)]
    key: [u8; 32],
    ready: watch::Sender<bool>,
}

impl Owner {
    /// A proved second start reports the first gateway and exits.
    pub(super) async fn start(
        root: &Path,
        port: u16,
        name: &str,
        form: &str,
        json: bool,
    ) -> Result<Option<Self>> {
        #[cfg(unix)]
        {
            let Some(files) = local::open(root, port, name, form, json).await? else {
                return Ok(None);
            };
            Ok(Some(Self {
                files,
                key: local::random()?,
                ready: watch::channel(false).0,
            }))
        }
        #[cfg(not(unix))]
        {
            // Keep the single-process preview on platforms without the Unix
            // profile permissions. Never write a key with unknown permissions.
            let _ = (root, port, name, form, json);
            Ok(Some(Self {
                ready: watch::channel(false).0,
            }))
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn data_file(&self, app: &str) -> Result<std::path::PathBuf> {
        self.files.data_file(app)
    }

    pub(super) async fn issuer(
        &self,
    ) -> Result<
        Option<(
            ever_one_app_gateway_server::vault::Vault,
            ever_one_app_gateway_server::store::Store,
        )>,
    > {
        #[cfg(unix)]
        return Ok(Some(self.files.issuer().await?));
        #[cfg(not(unix))]
        Ok(None)
    }

    pub(super) fn configure(
        &self,
        shell: ever_one_app_gateway_server::shell::Shell,
    ) -> ever_one_app_gateway_server::shell::Shell {
        #[cfg(unix)]
        let shell = shell.with_local_proof(self.key, self.ready.subscribe());
        shell
    }

    pub(super) fn announce(&mut self, port: u16, report: &Value) -> Result<()> {
        #[cfg(unix)]
        self.files.publish(port, self.key, report)?;
        #[cfg(not(unix))]
        let _ = (port, report);
        self.serving(true);
        Ok(())
    }

    pub(super) fn serving(&self, ready: bool) {
        self.ready.send_replace(ready);
    }
}
