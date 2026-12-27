//! Durable programs in the binary (spec 023): wiring the engine into the composition, and the
//! `ever-one programs` CLI over the core routes (`/v1/programs`, as the API key's account).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::Arc;

use anyhow::Context as _;
use clap::Subcommand;
use ever_one_core::Authorizer;
use ever_one_programs::{Engine, Programs};

use crate::composition::Composition;
use crate::config::Config;
use crate::db_roles::Pools;

/// The engine, in the resources under a type only this crate can name: plugins get a
/// [`ever_one_programs::Starter`], never the engine (its pool is the core's).
#[derive(Clone)]
pub(crate) struct Runtime(pub(crate) Engine);

/// Registers every plugin's program definitions with the engine (the boot fails on a duplicate,
/// a kind outside its plugin's namespace or a missing capability), and the engine's own
/// heartbeat; gives each such plugin's programs its own pool under per-plugin roles; and returns
/// the service the surfaces use.
pub(crate) fn wire(
    engine: &Engine,
    config: &Config,
    composition: &Composition,
    pools: &Pools,
    authorizer: Arc<dyn Authorizer>,
    staff: ever_one_staff_api::Staff,
) -> anyhow::Result<Programs> {
    engine
        .register_heartbeat(heartbeat(config)?)
        .context("register the heartbeat")?;
    let definitions = composition
        .host
        .programs()
        .context("register the plugins' programs")?;
    for definition in &definitions {
        engine
            .register_contributed(definition.as_ref())
            .with_context(|| format!("register program `{}`", definition.kind()))?;
    }
    let mut owned = BTreeMap::new();
    for plugin in composition.host.plugins() {
        let id = plugin.manifest().id.as_str();
        if !definitions
            .iter()
            .any(|d| ever_one_programs::owner_of(d.kind()) == id)
        {
            continue;
        }
        match pools.for_plugin(id) {
            Some(pool) => {
                owned.insert(id.to_owned(), pool);
            }
            // Under per-plugin roles a plugin's steps never run as the core (fail closed).
            None if pools.mode == ever_one_db::roles::RoleMode::Isolated => {
                anyhow::bail!(
                    "plugin `{id}` defines programs but has no database domain of its own"
                );
            }
            None => {}
        }
    }
    engine.set_plugin_pools(owned);
    if !definitions.is_empty() {
        tracing::info!(
            kinds = ?engine.kinds(),
            "programs: definitions registered"
        );
    }
    Ok(Programs::new(engine.clone(), authorizer, staff))
}

/// The dead-man heartbeat (decision 15a), from the installation setting
/// `ONE_PLUGIN_CONFIG={"programs": {"heartbeat_url": "https://…", "allow_private": false}}`; off
/// while the URL is unset (Q-H02-6). A URL the outbound rules refuse fails the boot.
fn heartbeat(config: &Config) -> anyhow::Result<ever_one_programs::upkeep::Heartbeat> {
    let settings = config.plugins.get("programs");
    let setting = |name: &str| settings.and_then(|s| s.get(name));
    ever_one_programs::upkeep::Heartbeat::new(
        setting("heartbeat_url").and_then(serde_json::Value::as_str),
        crate::config::is_loopback(&config.public_url),
        setting("allow_private")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))
}

/// `ever-one programs …`.
#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// The active workspace's programs, newest first.
    List {
        /// Only those acting on this subject (`res_…`).
        #[arg(long)]
        subject: Option<String>,
        /// `active`, or one status (`running`, `waiting`, `succeeded`, `failed`, `canceled`).
        #[arg(long)]
        status: Option<String>,
        /// The installation's programs instead (staff).
        #[arg(long)]
        installation: bool,
    },
    /// One program.
    Get {
        /// The program (`prg_…`).
        id: String,
    },
    /// A program's timeline.
    Events {
        /// The program (`prg_…`).
        id: String,
    },
    /// Sends a signal the program accepts (`cancel`, `wake`, …).
    Signal {
        /// The program (`prg_…`).
        id: String,
        /// The signal.
        name: String,
        /// Why (kept in the audit log).
        #[arg(long)]
        reason: Option<String>,
    },
    /// Cancels a program at its next step.
    Cancel {
        /// The program (`prg_…`).
        id: String,
        /// Why (kept in the audit log).
        #[arg(long)]
        reason: Option<String>,
    },
}

/// Exit code: done.
pub(crate) const EXIT_OK: i32 = 0;
/// Exit code: the platform refused.
pub(crate) const EXIT_REFUSED: i32 = 1;

/// A path segment, percent-encoded.
fn segment(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The request an action makes (method, path and query, body).
fn request(action: &Action) -> (reqwest::Method, String, Option<serde_json::Value>) {
    match action {
        Action::List {
            subject,
            status,
            installation,
        } => {
            let mut query = Vec::new();
            if let Some(s) = subject {
                query.push(format!("subject={}", segment(s)));
            }
            if let Some(s) = status {
                query.push(format!("status={}", segment(s)));
            }
            if *installation {
                query.push("scope=installation".to_owned());
            }
            let query = if query.is_empty() {
                String::new()
            } else {
                format!("?{}", query.join("&"))
            };
            (reqwest::Method::GET, format!("/v1/programs{query}"), None)
        }
        Action::Get { id } => (
            reqwest::Method::GET,
            format!("/v1/programs/{}", segment(id)),
            None,
        ),
        Action::Events { id } => (
            reqwest::Method::GET,
            format!("/v1/programs/{}/events", segment(id)),
            None,
        ),
        Action::Signal { id, name, reason } => (
            reqwest::Method::POST,
            format!("/v1/programs/{}/signal/{}", segment(id), segment(name)),
            Some(serde_json::json!({ "reason": reason })),
        ),
        Action::Cancel { id, reason } => (
            reqwest::Method::POST,
            format!("/v1/programs/{}/signal/cancel", segment(id)),
            Some(serde_json::json!({ "reason": reason })),
        ),
    }
}

/// Runs the command against `$ONE_URL` as `$ONE_API_KEY`; prints the JSON answer.
pub(crate) async fn command(action: &Action) -> anyhow::Result<i32> {
    let url = std::env::var("ONE_URL").context("ONE_URL is not set")?;
    let key = std::env::var("ONE_API_KEY").context("ONE_API_KEY is not set")?;
    let (method, path, body) = request(action);
    let http = reqwest::Client::new();
    let mut call = http
        .request(method, format!("{}{path}", url.trim_end_matches('/')))
        .bearer_auth(key);
    if let Some(body) = body {
        call = call.json(&body);
    }
    let response = call.send().await.context("reach the platform")?;
    let ok = response.status().is_success();
    let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    let text = serde_json::to_string_pretty(&body)?;
    if ok {
        writeln!(std::io::stdout(), "{text}")?;
        Ok(EXIT_OK)
    } else {
        writeln!(std::io::stderr(), "{text}")?;
        Ok(EXIT_REFUSED)
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, heartbeat, request};

    /// The heartbeat's installation setting: off when unset, on with an `https` URL, and a URL the
    /// outbound rules refuse fails the boot.
    #[test]
    fn the_heartbeat_setting_is_read_and_checked() {
        let config = |plugins: &str| {
            let plugins = plugins.to_owned();
            crate::config::Config::from_lookup(&move |name| match name {
                "ONE_PLUGIN_CONFIG" => Some(plugins.clone()),
                "ONE_PUBLIC_URL" => Some("https://one.example.com".to_owned()),
                _ => None,
            })
            .expect("a configuration")
        };
        assert!(!heartbeat(&config("{}")).expect("off").is_on());
        assert!(
            heartbeat(&config(
                r#"{"programs": {"heartbeat_url": "https://uptime.example.com/ping/1"}}"#
            ))
            .expect("on")
            .is_on()
        );
        for refused in [
            "http://uptime.example.com/ping/1",
            "https://user:secret@uptime.example.com/ping/1",
            "https://10.0.0.7/ping/1",
        ] {
            let setting = format!(r#"{{"programs": {{"heartbeat_url": "{refused}"}}}}"#);
            assert!(heartbeat(&config(&setting)).is_err(), "{refused}");
        }
        assert!(
            heartbeat(&config(
                r#"{"programs": {"heartbeat_url": "https://10.0.0.7/ping/1", "allow_private": true}}"#
            ))
            .is_ok(),
            "an on-premises monitor, when allowed"
        );
    }

    #[test]
    fn every_command_names_its_route() {
        let (m, p, _) = request(&Action::List {
            subject: Some("res_1".into()),
            status: Some("active".into()),
            installation: false,
        });
        assert_eq!(
            (m.as_str(), p.as_str()),
            ("GET", "/v1/programs?subject=res_1&status=active")
        );
        let (m, p, b) = request(&Action::Cancel {
            id: "prg_X/../y".into(),
            reason: Some("wrong release".into()),
        });
        assert_eq!(m.as_str(), "POST");
        assert_eq!(
            p, "/v1/programs/prg_X%2F..%2Fy/signal/cancel",
            "ids cannot escape the path"
        );
        assert_eq!(b.unwrap()["reason"], "wrong release");
        let (_, p, _) = request(&Action::Signal {
            id: "prg_1".into(),
            name: "wake".into(),
            reason: None,
        });
        assert_eq!(p, "/v1/programs/prg_1/signal/wake");
    }
}
