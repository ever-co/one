//! Map a validated S1 declaration to a private per-run worker binding.
use anyhow::{Context as _, Result, ensure};
use serde_json::Value;

#[derive(PartialEq, Eq)]
pub(super) struct Need {
    pub(super) binding: String,
    strong: bool,
}

pub(super) fn declarations(spec: &mut Value) -> Result<Vec<Need>> {
    let Some(needs) = spec
        .as_object_mut()
        .context("missing App spec")?
        .remove("needs")
    else {
        return Ok(vec![]);
    };
    let entries = needs.as_array().context("expected App needs")?;
    ensure!(entries.len() <= 32, "declare at most 32 local stores");
    let mut result = Vec::new();
    for entry in entries {
        ensure!(
            entry["type"] == "keyValue"
                && entry.as_object().is_some_and(|o| o
                    .keys()
                    .all(|k| matches!(k.as_str(), "name" | "type" | "consistency"))),
            "local workers support keyValue needs without external stores or other options"
        );
        let name = entry["name"].as_str().context("missing local store name")?;
        ensure!(
            !name.is_empty()
                && name.len() <= 32
                && name.starts_with(|c: char| c.is_ascii_lowercase())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid local store name"
        );
        let binding = name.to_ascii_uppercase().replace('-', "_");
        ensure!(
            !matches!(
                binding.as_str(),
                "ASSETS"
                    | "EVER"
                    | "EVER_APP_ID"
                    | "EVER_APP_URL"
                    | "EVER_GATEWAY_URL"
                    | "EVER_ENVIRONMENT"
            ) && !result.iter().any(|need: &Need| need.binding == binding),
            "duplicate or reserved local binding"
        );
        let strong = match entry.get("consistency") {
            None => false,
            Some(value) if value == "eventual" => false,
            Some(value) if value == "strong" => true,
            _ => anyhow::bail!("unknown keyValue consistency"),
        };
        result.push(Need { binding, strong });
    }
    Ok(result)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) use linux::Running;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use super::super::literal;
    use super::{Need, Result};
    use crate::app_dev::owner::Owner;
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use tokio::{net::UnixListener, task::JoinHandle};

    pub(in crate::app_dev::worker) struct Running {
        pub(in crate::app_dev::worker) path: PathBuf,
        key: String,
        task: JoinHandle<()>,
    }

    impl Running {
        pub(in crate::app_dev::worker) async fn start(
            dir: &Path,
            owner: Option<&Owner>,
            app: &str,
            needs: &[Need],
        ) -> Result<Self> {
            let names = needs.iter().map(|n| n.binding.clone()).collect::<Vec<_>>();
            let database = match owner {
                Some(owner) => owner.data_file(app)?,
                None => PathBuf::from(":memory:"),
            };
            let local = ever_one_local_needs::Local::open(
                &database,
                &names,
                ever_one_crypto::random_key()?,
            )
            .await?;
            let key = local.transport_key();
            let path = dir.join("data.sock");
            let socket = UnixListener::bind(&path)?;
            let task = tokio::spawn(async move {
                tokio::select! {
                    _=axum::serve(socket,local.router())=>{},
                    ()=local.sweep()=>{},
                }
            });
            Ok(Self { path, key, task })
        }

        pub(in crate::app_dev::worker) fn serving(&self) -> bool {
            !self.task.is_finished()
        }

        pub(in crate::app_dev::worker) fn config(
            &self,
            needs: &[Need],
        ) -> (String, String, String) {
            let module = literal(include_str!("kv.js"));
            let key = literal(&self.key);
            let extension = format!(
                r#"extensions=[(modules=[(name="ever-internal:kv",internal=true,esModule={module})])],"#
            );
            let service = format!(
                r#"(name="local-data",external=(address="unix:/data.sock",http=(
                injectRequestHeaders=[(name="X-Ever-Binding",value={key})]))),"#
            );
            let mut bindings = String::new();
            for need in needs {
                let binding = literal(&need.binding);
                let _ = write!(
                    bindings,
                    r#",(name={binding},wrapped=(moduleName="ever-internal:kv",innerBindings=[
                    (name="GATE",service="local-data"),(name="NAME",text={binding})]))"#
                );
            }
            (extension, service, bindings)
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
