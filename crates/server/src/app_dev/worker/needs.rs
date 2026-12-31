//! Map a validated S1 declaration to a private per-run worker binding.
use anyhow::{Context as _, Result, ensure};
use serde_json::Value;

#[derive(PartialEq, Eq)]
pub(super) struct Need {
    pub(super) binding: String,
    strong: bool,
    pub(super) sql: Option<Vec<(String, String)>>,
}

pub(super) fn declarations(
    spec: &mut Value,
    mut schemas: std::collections::BTreeMap<String, Vec<(String, String)>>,
) -> Result<Vec<Need>> {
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
        let sql = entry["type"] == "sql";
        let fields = entry.as_object().context("invalid local need")?;
        if sql {
            ensure!(
                entry["engines"]
                    .as_array()
                    .is_some_and(|engines| engines.iter().any(|e| e == "sqlite" || e == "any"))
                    && fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "name" | "type" | "engines" | "migrations")),
                "local SQL requires SQLite without external stores, version requirements or extensions"
            );
        } else {
            ensure!(
                entry["type"] == "keyValue"
                    && fields
                        .keys()
                        .all(|k| matches!(k.as_str(), "name" | "type" | "consistency")),
                "local workers support only keyValue and SQLite stores without external services"
            );
        }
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
        let sql = if sql {
            Some(
                schemas
                    .remove(name)
                    .context("declare a directory of additive SQLite migrations")?,
            )
        } else {
            None
        };
        result.push(Need {
            binding,
            strong,
            sql,
        });
    }
    Ok(result)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) use linux::Running;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use super::super::{
        events::{Definitions, service::Events},
        literal,
        mail::Outbox,
    };
    use super::{Need, Result};
    use crate::app_dev::owner::Owner;
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use tokio::{net::UnixListener, task::JoinHandle};

    pub(in crate::app_dev::worker) struct Running {
        pub(in crate::app_dev::worker) path: PathBuf,
        key: String,
        pub(in crate::app_dev::worker) events: Option<Events>,
        pub(in crate::app_dev::worker) outbox: Option<Outbox>,
        task: JoinHandle<()>,
    }

    impl Running {
        pub(in crate::app_dev::worker) async fn start(
            dir: &Path,
            owner: Option<&Owner>,
            app: &str,
            needs: &[Need],
            capture_mail: bool,
            definitions: &Definitions,
        ) -> Result<Self> {
            let names = needs
                .iter()
                .filter(|n| n.sql.is_none())
                .map(|n| n.binding.clone())
                .collect::<Vec<_>>();
            let mut databases = Vec::new();
            for need in needs {
                if let Some(steps) = &need.sql {
                    let name = need.binding.clone();
                    let path = owner
                        .map(|owner| owner.data_file(&format!("sql\0{app}\0{name}")))
                        .transpose()?;
                    databases.push(ever_one_local_needs::Database {
                        name,
                        path,
                        migrations: steps.clone(),
                    });
                }
            }
            let database = match owner.filter(|_| !names.is_empty()) {
                Some(owner) => owner.data_file(app)?,
                None => PathBuf::from(":memory:"),
            };
            let mut local = ever_one_local_needs::Local::open(
                &database,
                &names,
                ever_one_crypto::random_key()?,
            )
            .await?;
            ever_one_local_needs::Local::prepare(&mut local, databases)
                .await
                .map_err(anyhow::Error::msg)?;
            let key = local.transport_key();
            let outbox = capture_mail.then(Outbox::default);
            let mut router = local.router();
            if let Some(mail) = &outbox {
                router = router.merge(mail.router(&local));
            }
            let events = if definitions.is_empty() {
                None
            } else {
                let capture = Events::new(definitions)?;
                router = router.merge(capture.router(&local));
                Some(capture)
            };
            let path = dir.join("data.sock");
            let socket = UnixListener::bind(&path)?;
            let task = tokio::spawn(async move {
                tokio::select! {
                    _=axum::serve(socket,router)=>{},
                    ()=local.sweep()=>{},
                }
            });
            Ok(Self {
                path,
                key,
                events,
                outbox,
                task,
            })
        }

        pub(in crate::app_dev::worker) fn serving(&self) -> bool {
            !self.task.is_finished()
        }

        pub(in crate::app_dev::worker) fn config(
            &self,
            needs: &[Need],
        ) -> (String, String, String) {
            let module = literal(include_str!("kv.js"));
            let sql = literal(include_str!("sql.js"));
            let key = literal(&self.key);
            let extension = format!(
                r#"extensions=[(modules=[(name="ever-internal:kv",internal=true,esModule={module}),(name="ever-internal:sql",internal=true,esModule={sql})])],"#
            );
            let service = format!(
                r#"(name="local-data",external=(address="unix:/data.sock",http=(
                injectRequestHeaders=[(name="X-Ever-Binding",value={key})]))),"#
            );
            let mut bindings = String::new();
            for need in needs {
                let binding = literal(&need.binding);
                let kind = if need.sql.is_some() { "sql" } else { "kv" };
                let _ = write!(
                    bindings,
                    r#",(name={binding},wrapped=(moduleName="ever-internal:{kind}",innerBindings=[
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
