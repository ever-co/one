//! `ever-node` — the node agent as a binary of its own (spec 025 / H04 decision 1).
//!
//! The same code path as `ever-one connect` (`ever_one_runner_agent::connect`), packaged without
//! the platform: a static binary for hosts where the agent runs outside the engine (VM hosts,
//! Podman hosts, a systemd unit) and the image of the node sandbox. It also runs the runner
//! jobs it is handed, as `ever-one` does (`ever-node runner`).
//!
//! ```text
//! ever-node [connect]   the agent (ONE_AGENT_URL, ONE_AGENT_TOKEN or ONE_AGENT_ENROLL, …)
//! ever-node runner      one runner job (started by the agent itself)
//! ever-node site        a site container's entry point
//! ever-node inventory   what already runs on this machine, read-only (`--json` for the inventory itself)
//! ever-node version     prints the version
//! ```

use std::collections::BTreeMap;
use std::io::Write as _;
use std::process::ExitCode;

use tokio_util::sync::CancellationToken;

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("ONE_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn fail(what: &str, error: &dyn std::fmt::Display) -> ExitCode {
    tracing::error!(%error, "{what}");
    ExitCode::FAILURE
}

/// The scanner of this machine with the probe families this binary was built with
/// (spec 080 / H59).
fn scanner(env: &BTreeMap<String, String>) -> std::sync::Arc<dyn ever_one_discovery_api::Scanner> {
    std::sync::Arc::new(ever_one_discovery_scan::StandardScanner::new(
        ever_one_discovery_scan::standard(),
        ever_one_discovery_scan::host_from_env(env),
    ))
}

/// `ever-node inventory`: scans this machine and prints what it found. Nothing is sent
/// anywhere and nothing on the machine is changed, so it can be tried before connecting.
async fn inventory(env: &BTreeMap<String, String>, json: bool) -> ExitCode {
    let found = scanner(env)
        .scan(&ever_one_discovery_api::ScanRequest::default())
        .await;
    let text = if json {
        match serde_json::to_string_pretty(&found) {
            Ok(text) => text,
            Err(e) => return fail("inventory", &e),
        }
    } else {
        ever_one_discovery_scan::table(&found, &ever_one_discovery_api::ItemKinds::new())
    };
    let _ = writeln!(std::io::stdout(), "{}", text.trim_end());
    ExitCode::SUCCESS
}

async fn connect(env: &BTreeMap<String, String>) -> ExitCode {
    let mut cfg = match ever_one_runner_agent::connect::ConnectConfig::from_env(env) {
        Ok(cfg) => cfg,
        Err(e) => return fail("agent configuration", &e),
    };
    // One may read or operate what a person adopted, where it runs: `adopted.*`, only on the
    // objects of the alias map One sent, each one this scanner found (spec 080 / H59 decision
    // 23). Off unless the host's owner sets `ONE_AGENT_ADOPTED` to `read` or `control`.
    let scanner = scanner(env);
    let host = ever_one_discovery_scan::host_from_env(env);
    // What runs here is scanned again soon after it changed (spec 080): the engine's events,
    // through its socket (looked for at each attempt: the engine may come up later).
    let watch = ever_one_discovery_scan::watch(&host);
    let settings = ever_one_runner_agent::adopted::Settings::from_env(
        env,
        cfg.state_dir.as_deref(),
        &host.root,
    );
    let set = ever_one_adopted::standard(&host.root, host.engine_socket.as_deref());
    // One may ask what already runs here: `inventory.scan`, read-only; every scan says what this
    // node carries out in place, so One offers nothing else.
    cfg.handlers =
        std::mem::take(&mut cfg.handlers).merge(ever_one_runner_agent::inventory::handlers(
            ever_one_runner_agent::adopted::advertising(scanner.clone(), &set, &settings),
        ));
    cfg.handlers = std::mem::take(&mut cfg.handlers).merge(
        ever_one_runner_agent::adopted::handlers(set, scanner, settings),
    );
    // Jobs run as children with only their own environment; keep the token out of reach.
    ever_one_runner_agent::harden_process();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });
    if let Some(watch) = watch {
        tokio::spawn(ever_one_runner_agent::changes::run(
            watch,
            cfg.outbox.clone(),
            cancel.clone(),
        ));
    }
    match ever_one_runner_agent::connect::connect(cfg, cancel).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail("connect", &e),
    }
}

/// `volume-helper [--host-ns] [--keys-stdin] '<operation as JSON>'` (spec 034 / H13 decision 8):
/// one privileged step of the `image` driver, run by the agent in a one-shot privileged container
/// of this image; the answer is one line of JSON on standard output, and the exit code says whether
/// it worked. `--host-ns`: mount in the host's mount namespace (the container shares the host's
/// processes). `--keys-stdin`: an encrypted image's keys come as one line of JSON on standard
/// input.
fn volume_helper() -> ExitCode {
    use ever_one_runner_agent::volume_helper::{HelperOp, Keys, SystemHost, answer_line, run_with};
    let args: Vec<String> = std::env::args().skip(2).collect();
    let host = if args.iter().any(|a| a == "--host-ns") {
        SystemHost::through_host_namespace()
    } else {
        SystemHost::here()
    };
    let arg = args
        .iter()
        .rfind(|a| !a.starts_with("--"))
        .cloned()
        .unwrap_or_default();
    // An encrypted image's keys: one line of JSON on standard input, never an argument.
    let keys = if args.iter().any(|a| a == "--keys-stdin") {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("the keys could not be read: {e}"))
            .and_then(|_| Keys::from_line(&line))
    } else {
        Ok(Keys::default())
    };
    let result = keys.and_then(|keys| {
        serde_json::from_str::<HelperOp>(&arg)
            .map_err(|e| format!("not an operation of the volume helper: {e}"))
            .and_then(|op| run_with(&host, &op, &keys))
    });
    let (line, code) = answer_line(&result);
    let _ = writeln!(std::io::stdout(), "{line}");
    exit_code(code)
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let command = std::env::args().nth(1).unwrap_or_else(|| "connect".into());
    match command.as_str() {
        "connect" => connect(&env).await,
        "runner" => match ever_one_runner_agent::AgentConfig::from_env(&env) {
            Ok(cfg) => match Box::pin(ever_one_runner_agent::run(cfg)).await {
                Ok(code) => exit_code(code),
                Err(e) => fail("runner", &e),
            },
            Err(e) => fail("runner configuration", &e),
        },
        "site" => match ever_one_runner_agent::site::run(&env).await {
            Ok(code) => exit_code(code),
            Err(e) => fail("site", &e),
        },
        "inventory" => inventory(&env, std::env::args().any(|arg| arg == "--json")).await,
        "volume-helper" => volume_helper(),
        "version" | "--version" | "-V" => {
            let _ = writeln!(std::io::stdout(), "ever-node {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        other => {
            let _ = writeln!(
                std::io::stderr(),
                "ever-node: unknown command `{other}` (connect, runner, site, inventory, volume-helper, \
                 version)"
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    /// Each in-place provider names, as the probes that find what it acts on, probes this binary's
    /// scanner runs: the agent judges a kept scan for a map by them.
    #[test]
    fn every_in_place_provider_names_probes_this_scanner_runs() {
        let probes = super::scanner(&BTreeMap::new()).probes();
        let set = ever_one_adopted::standard(Path::new("/"), Some(Path::new("/run/engine.sock")));
        assert_eq!(set.kinds().len(), 3, "containers, stacks and services");
        for kind in set.kinds() {
            let named = set.probes(kind);
            assert!(!named.is_empty(), "{kind}");
            for probe in named {
                assert!(
                    probes.iter().any(|run| run == probe),
                    "{kind}: `{probe}` is not among {probes:?}"
                );
            }
        }
    }
}
