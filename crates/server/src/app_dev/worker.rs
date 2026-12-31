//! A validated, prebuilt JS worker behind the same local gateway as installed files.
mod assets;
pub(crate) mod events;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod mail;
mod needs;
pub(super) mod settings;

use anyhow::{Context as _, Result, ensure};
use axum::body::Bytes;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

pub(crate) fn available() -> Result<()> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return linux::binary().map(|_| ());
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    anyhow::bail!("local worker execution requires Linux x86-64 or WSL with Bubblewrap")
}

#[derive(PartialEq, Eq)]
pub(crate) struct Bundle {
    pub(crate) name: String,
    pub(super) roles: Vec<String>,
    modules: String,
    flags: &'static str,
    date: String,
    front: &'static str,
    binding: String,
    services: String,
    echo: Option<String>,
    capture_mail: bool,
    events: events::Definitions,
    needs: Vec<needs::Need>,
    settings: settings::Settings,
}

// A module's code is text, never a Cap'n Proto expression, import or path.
fn literal(text: &str) -> String {
    let mut result = String::from("\"");
    for b in text.bytes() {
        if matches!(b, b' '..=b'~') && !matches!(b, b'"' | b'\\') {
            result.push(char::from(b));
        } else {
            let _ = write!(result, "\\x{b:02x}");
        }
    }
    result.push('"');
    result
}

/// Role descriptions, data stores and echo classes only apply to local development.
/// Ordinary installation still requires full gateway and service support.
pub(crate) fn preview(
    root: &Path,
    name: &str,
    spec: &Value,
    modules: &BTreeMap<String, Bytes>,
    files: &BTreeMap<String, Bytes>,
    schemas: BTreeMap<String, Vec<(String, String)>>,
    events: events::Definitions,
) -> Result<Bundle> {
    let mut base = spec.clone();
    // The local operation list was checked during snapshot construction.
    // It does not expose a tool endpoint or add any role to a request.
    base.as_object_mut()
        .context("invalid App spec")?
        .remove("tools");
    if !events.is_empty() {
        base.as_object_mut()
            .context("missing App spec")?
            .remove("events");
    }
    let mut roles = Vec::new();
    if let Some(access) = base.get_mut("access").and_then(Value::as_object_mut)
        && let Some(entries) = access.remove("roles")
    {
        for entry in entries.as_array().context("missing role definitions")? {
            roles.push(
                entry["name"]
                    .as_str()
                    .context("missing role name")?
                    .to_owned(),
            );
        }
    }
    let models = if let Some(ai) = spec.get("ai") {
        ensure!(
            ai.as_object().is_some_and(|o| o.len() == 1),
            "only ai.classes is supported by the local echo model"
        );
        let classes = ai["classes"].as_array().context("missing model classes")?;
        ensure!(
            !classes.is_empty() && classes.len() <= 3,
            "declare chat, fast or reasoning for local development"
        );
        let mut names = Vec::new();
        for class in classes {
            ensure!(
                class.as_object().is_some_and(|o| o
                    .keys()
                    .all(|field| matches!(field.as_str(), "name" | "purpose" | "required"))),
                "unsupported local model settings"
            );
            let model = class["name"].as_str().context("missing model class")?;
            ensure!(
                matches!(model, "chat" | "fast" | "reasoning") && !names.contains(&model),
                "only distinct chat, fast and reasoning classes have a local echo model"
            );
            names.push(model);
        }
        base.as_object_mut()
            .context("invalid App spec")?
            .remove("ai");
        Some(serde_json::to_string(&names)?)
    } else {
        None
    };
    let mail = base
        .as_object_mut()
        .context("missing App spec")?
        .remove("mail");
    ensure!(
        mail.as_ref().is_none_or(|m| m
            .as_object()
            .is_some_and(|o| o.keys().all(|k| k == "sends"))),
        "only outgoing test mail is supported during local development"
    );
    let needs = needs::declarations(&mut base, schemas)?;
    let settings = settings::Settings::read(root, &mut base, &needs)?;
    let mut bundle = build(name, &base, modules, files)?;
    bundle.settings = settings;
    bundle.capture_mail = mail.is_some_and(|m| m["sends"] == true);
    bundle.events = events;
    bundle.needs = needs;
    bundle.echo = models;
    bundle.roles = roles;
    Ok(bundle)
}

impl Bundle {
    pub(crate) fn next_setting(&self) -> Option<String> {
        self.settings.next()
    }

    pub(crate) fn check_settings(&self) -> Result<()> {
        ensure!(
            self.settings.complete(),
            "supply required settings in .ever/secrets.env. Run ever one status --local"
        );
        Ok(())
    }

    pub(crate) fn settings(&self) -> BTreeMap<&str, &'static str> {
        self.settings.report()
    }
}

pub(crate) fn build(
    name: &str,
    spec: &Value,
    modules: &BTreeMap<String, Bytes>,
    files: &BTreeMap<String, Bytes>,
) -> Result<Bundle> {
    crate::app_release::compatible_spec(spec, false)?;
    let runtime = &spec["runtime"];
    ensure!(
        runtime["form"] == "worker" && runtime.get("alternatives").is_none(),
        "choose one worker runtime form"
    );
    let worker = &runtime["worker"];
    ensure!(
        worker
            .as_object()
            .is_some_and(|fields| fields.keys().all(|k| matches!(
                k.as_str(),
                "entry" | "compatibilityDate" | "nodeCompatibility" | "assets"
            ))),
        "local workers support prebuilt modules without custom limits or external bindings"
    );
    let entry = worker["entry"]
        .as_str()
        .and_then(|s| s.rsplit_once('/'))
        .map(|(_, f)| f)
        .context("put the prebuilt worker in a dedicated output folder")?;
    let date = worker["compatibilityDate"]
        .as_str()
        .context("set a compatibility date")?;
    ensure!(
        date.len() == 10 && date.bytes().all(|b| b.is_ascii_digit() || b == b'-'),
        "invalid worker date"
    );
    ensure!(
        modules.contains_key(entry)
            && modules.len() <= 256
            && modules.values().map(Bytes::len).sum::<usize>() <= 10 * 1024 * 1024,
        "expected the worker entry and at most 256 modules totaling 10 MiB"
    );
    let mut items = Vec::new();
    for (path, bytes) in modules {
        ensure!(
            matches!(path.rsplit_once('.'), Some((_, "js" | "mjs")))
                && path.split('/').all(|p| !p.is_empty()
                    && !p.starts_with('.')
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "only prebuilt JavaScript modules with simple names are supported locally"
        );
        let text = std::str::from_utf8(bytes).context("expected UTF-8 module")?;
        let item = format!("(name = {}, esModule = {})", literal(path), literal(text));
        if path == entry {
            items.insert(0, item);
        } else {
            items.push(item);
        }
    }
    let modules = items.join(",\n");
    let flags = if worker["nodeCompatibility"] == false {
        ""
    } else {
        "\"nodejs_compat\""
    };
    let assets::Services { binding, services } = assets::services(worker, date, files)?;
    let front = if services.is_empty() {
        "app"
    } else {
        "dispatch"
    };
    Ok(Bundle {
        name: name.to_owned(),
        modules,
        flags,
        date: date.to_owned(),
        front,
        binding,
        services,
        echo: None,
        capture_mail: false,
        events: events::Definitions::default(),
        needs: vec![],
        settings: settings::Settings::default(),
        roles: vec![],
    })
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Bundle {
    pub(crate) fn check_migrations(&self) -> Result<()> {
        for steps in self.needs.iter().filter_map(|n| n.sql.as_ref()) {
            ever_one_local_needs::Database::check(steps).map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    fn config(
        &self,
        keys: &super::gateway::LocalKeys,
        url: &str,
        connection: &str,
        data: Option<&needs::Running>,
    ) -> Vec<u8> {
        let (extensions, store, kv) = data.map(|s| s.config(&self.needs)).unwrap_or_default();
        let Self {
            modules,
            flags,
            date,
            front,
            binding,
            services,
            ..
        } = self;
        let ingress = literal(include_str!("worker/ingress.js"));
        let field = literal(ever_one_app_gateway_core::LOCAL_WORKER_FIELD);
        let connection = literal(connection);
        let script = literal(include_str!("worker/services.js"));
        let echo_script = literal(include_str!("worker/echo.js"));
        let echo = if keys.environment == "local" {
            self.echo.as_deref()
        } else {
            None
        };
        let echo = literal(echo.unwrap_or("[]"));
        let capture =
            if (self.capture_mail || !self.events.is_empty()) && keys.environment == "local" {
                r#",(name="CAPTURE",service="local-data")"#
            } else {
                ""
            };
        let settings = if keys.environment == "local" {
            self.settings.bindings()
        } else {
            String::new()
        };
        let public = literal(&keys.public);
        let issuer = literal(&keys.origin);
        let environment = literal(keys.environment);
        let url = literal(url);
        let extra = if binding.is_empty() {
            String::new()
        } else {
            format!(",{binding}")
        };
        format!(
            r#"using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  {extensions}
  services = [
   (name="ingress", worker=(modules=[(name="ingress.js", esModule={ingress})],
      compatibilityDate="{date}", globalOutbound="internet",
      bindings=[(name="NEXT",service="{front}"),(name="KEY",text={connection}),(name="FIELD",text={field})])),
   (name = "app", worker = (modules = [{modules}], compatibilityDate = "{date}",
      compatibilityFlags = [{flags}], globalOutbound = "internet", bindings = [
        (name="EVER", service="ever"), (name="EVER_ENVIRONMENT", text={environment}),
        (name="EVER_APP_URL", text={url}), (name="EVER_APP_ID", text="app_local"),
        (name="EVER_GATEWAY_URL", text={issuer}){extra}{kv}{settings}
      ])),{services}{store}
   (name="ever", worker=(modules=[(name="services.js", esModule={script}),(name="echo.js",esModule={echo_script})],
      compatibilityDate="{date}", globalOutbound="internet",
      bindings=[(name="ISSUER",text={issuer}), (name="PUBLIC_KEYS",json={public}),(name="MODELS",json={echo}){capture}])),
   (name = "internet", network = (allow = [], deny = ["0.0.0.0/0","::/0"])),
  ],
  sockets = [(name = "http", http = (), service = "ingress")],
);"#
        )
        .into_bytes()
    }
}

/// Test a fixed worker with a new issuer and in-memory stores. Never
/// consult or modify an interactive gateway's selection or listening port.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) async fn test(
    root: &Path,
    bundle: &Bundle,
    test: &super::test_run::TestRun,
    machine: bool,
) -> Result<i32> {
    bundle.check_settings()?;
    let selection = super::people::Selection::for_folder(root, &bundle.roles)?;
    let wanted = test.person.as_deref().unwrap_or("Visitor");
    let actor = selection
        .roster
        .people
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
        .map(|(_, actor)| actor.clone())
        .context("unknown test person, see dev people")?;
    let (_sender, receiver) = tokio::sync::watch::channel(actor);
    let mut runtime = linux::Runtime::new()?;
    let (listener, host, url) = super::reserve(0).await?;
    let (gateway, keys) = super::gateway::worker(
        &listener,
        &host,
        runtime.socket(),
        None,
        Some((&selection.roster, receiver)),
    )
    .await?;
    let (worker, connection) = ever_one_app_gateway_server::serve::LocalWorker::open(None)?;
    if !bundle.needs.is_empty() || bundle.capture_mail || !bundle.events.is_empty() {
        runtime.start_data(None, bundle).await?;
    }
    runtime.load(bundle, &keys, &url, &connection).await?;
    let running = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        gateway.start_worker(listener, Some(worker)),
    )
    .await??;
    let result = test.execute(root, &url, machine).await;
    let healthy = runtime.serving();
    running.drain().await;
    runtime.stop().await;
    ensure!(healthy?, "worker stopped during test");
    result
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn reload(root: &Path) -> Option<Bundle> {
    let folder = root.to_owned();
    tokio::task::spawn_blocking(move || {
        super::check_secrets(&folder).ok()?;
        crate::app_author::preview_worker(&folder).ok()?
    })
    .await
    .ok()?
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn reload_timer() -> tokio::time::Interval {
    // A series of selector requests must not postpone policy and source checks.
    let refresh = std::time::Duration::from_millis(750);
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + refresh, refresh);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) async fn serve(
    bundle: Bundle,
    port: u16,
    root: Option<&Path>,
    mut report: Value,
    json: bool,
) -> Result<()> {
    use serde_json::json;
    bundle.check_settings()?;
    let selection = root
        .map(|p| super::people::Selection::for_folder(p, &bundle.roles))
        .transpose()?;
    let mut owner = match root {
        Some(path) => {
            let Some(owner) =
                super::owner::Owner::start(path, port, &bundle.name, "worker", json).await?
            else {
                return Ok(());
            };
            Some(owner)
        }
        None => None,
    };
    let (writer, reader) = tokio::sync::watch::channel(
        selection
            .as_ref()
            .map(super::people::Selection::current)
            .unwrap_or_default(),
    );
    let mut runtime = linux::Runtime::new()?;
    let (listener, host, url) = super::reserve(port).await?;
    let assigned = listener.local_addr()?.port();
    let (gateway, keys) = super::gateway::worker(
        &listener,
        &host,
        runtime.socket(),
        owner.as_ref(),
        selection.as_ref().map(|s| (&s.roster, reader)),
    )
    .await?;
    let (panel, requests) = if root.is_some() {
        let (panel, link, requests) =
            ever_one_app_gateway_server::serve::LocalSwitcher::open(listener.local_addr()?.port())?;
        report["peopleUrl"] = json!(link);
        (Some(panel), Some(requests))
    } else {
        (None, None)
    };
    let (worker, connection) = ever_one_app_gateway_server::serve::LocalWorker::open(panel)?;
    if !bundle.needs.is_empty() || bundle.capture_mail || !bundle.events.is_empty() {
        let owner = owner
            .as_ref()
            .context("local data requires a foreground development preview")?;
        runtime.start_data(Some(owner), &bundle).await?;
        report["localStores"] = json!(bundle.needs.iter().map(|n| &n.binding).collect::<Vec<_>>());
    }
    runtime.load(&bundle, &keys, &url, &connection).await?;
    let running = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        gateway.start_worker(listener, Some(worker)),
    )
    .await??;
    report["url"] = json!(url);
    report["status"] = json!("serving");
    report["gateway"] = json!("local");
    report["form"] = json!("worker");
    report["name"] = json!(bundle.name);
    report["outbound"] = json!("disabled");
    if !bundle.events.is_empty() {
        report["events"] = json!("captured locally only");
    }
    if bundle.capture_mail {
        report["mail"] = json!("captured locally only");
    }
    if bundle.echo.is_some() {
        report["models"] = json!("local echo only");
    }
    if let Some(owner) = owner.as_mut() {
        owner.announce(assigned, &report)?;
    }
    crate::app_release::output(json, &report)?;
    let preview = Preview {
        connection,
        root,
        owner: owner.as_ref(),
        selection,
        requests,
        writer,
    };
    let result = preview.follow(&mut runtime, bundle, &keys, &url).await;
    if let Some(owner) = &owner {
        owner.serving(false);
    }
    running.drain().await;
    runtime.stop().await;
    result
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct Preview<'a> {
    connection: String,
    root: Option<&'a Path>,
    owner: Option<&'a super::owner::Owner>,
    selection: Option<super::people::Selection>,
    requests:
        Option<tokio::sync::mpsc::Receiver<ever_one_app_gateway_server::serve::SelectionRequest>>,
    writer: tokio::sync::watch::Sender<ever_one_app_gateway_core::PreviewPerson>,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl Preview<'_> {
    async fn follow(
        self,
        runtime: &mut linux::Runtime,
        mut bundle: Bundle,
        keys: &super::gateway::LocalKeys,
        url: &str,
    ) -> Result<()> {
        use std::io::Write as _;
        let Self {
            connection,
            root,
            owner,
            selection,
            mut requests,
            writer,
        } = self;
        let mut paused = false;
        let stop = tokio::signal::ctrl_c();
        tokio::pin!(stop);
        let mut reload_at = reload_timer();
        loop {
            tokio::select! {
                _=&mut stop => break Ok(()),
                request=async {
                    match &mut requests {
                        Some(rx)=>rx.recv().await,
                        None=>std::future::pending().await,
                    }
                }=>{
                    let Some(request)=request else { requests=None; continue };
                    let (Some(root),Some(selector))=(root,selection.as_ref()) else {continue};
                    if !paused {
                        if request.outbox() {
                            if !request.canceled() && selector.matches(root,&bundle.roles) {
                                let entries = runtime.outbox(request.events());
                                request.answer_outbox(&entries);
                            }
                        } else {
                            selector.answer(request,root,&bundle.roles,&bundle.name,&writer);
                        }
                    }
                },
                _=reload_at.tick()=>{
                    if !paused && !runtime.serving()? {
                        break Err(anyhow::anyhow!("worker stopped unexpectedly"));
                    }
                    let Some(root)=root else {continue};
                    let next=reload(root).await.filter(|b|b.name==bundle.name && b.roles == bundle.roles && b.needs==bundle.needs && b.capture_mail==bundle.capture_mail && b.events==bundle.events);
                    let valid=selection.as_ref().is_some_and(|s| s.matches(root,&bundle.roles));
                    let next=next.filter(|b|valid && b.settings.complete() && b.settings.same_inputs(&bundle.settings));
                    writer.send_replace(if next.is_some() {
                        selection.as_ref().map(super::people::Selection::current).unwrap_or_default()
                    } else {ever_one_app_gateway_core::PreviewPerson::Visitor});
                    if let Some(next)=next{
                        if !paused && next==bundle {continue;}
                        if runtime.load(&next,keys,url,&connection).await.is_ok() {
                            if bundle.echo != next.echo && next.echo.is_some() {
                                let _=writeln!(std::io::stderr(),"Models use the local echo fixture only.");
                            }
                            bundle=next;
                            if paused {
                                let _=writeln!(std::io::stderr(),"Worker preview resumed.");
                            }
                            if let Some(owner)=&owner {owner.serving(true);}
                            paused=false;
                            continue;
                        }
                    }
                    if let Some(owner)=&owner {owner.serving(false);}
                    runtime.stop().await;
                    if !paused {
                        let _=writeln!(std::io::stderr(),"Worker preview paused. Check the original name, document and modules. Restart dev after changing bindings, roles or test people.");
                    }
                    paused=true;
                }
            }
        }
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub(crate) async fn serve(
    bundle: Bundle,
    _port: u16,
    _root: Option<&Path>,
    _report: Value,
    _json: bool,
) -> Result<()> {
    drop(bundle);
    anyhow::bail!("local worker execution requires Linux x86-64 or WSL with Bubblewrap")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_text_cannot_change_worker_settings() {
        assert_eq!(literal("a\"\n\\é"), "\"a\\x22\\x0a\\x5c\\xc3\\xa9\"");
    }
}
