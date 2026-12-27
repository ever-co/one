//! The commands the agent handles itself (spec 025 / H04 decision 13): `doctor`, `facts` and
//! `engine.info`. Later specs add their handlers with [`Handlers::with`]; what is registered is
//! what the agent advertises in `hello`.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_node_proto::command::{self, Command, ErrorCode, Outcome};

use crate::facts::{FactsSource, Probe};
use crate::link::{CommandHandler, Handlers};

struct FactsCommand(Arc<dyn FactsSource>);

#[async_trait]
impl CommandHandler for FactsCommand {
    async fn handle(&self, _command: &Command) -> Outcome {
        match serde_json::to_value(self.0.facts().await) {
            Ok(value) => Outcome::Ok { value },
            Err(e) => Outcome::error(ErrorCode::FAILED, e.to_string()),
        }
    }
}

struct EngineInfo(Probe);

#[async_trait]
impl CommandHandler for EngineInfo {
    async fn handle(&self, _command: &Command) -> Outcome {
        match crate::facts::engine(&self.0.engine_socket).await {
            Some(engine) => Outcome::Ok {
                value: serde_json::to_value(engine).unwrap_or_default(),
            },
            None => Outcome::error(
                ErrorCode::NOT_FOUND,
                "no container engine answers on this node",
            ),
        }
    }
}

/// The handlers every node agent has. `facts` answers what `facts` reports: the facts the link's
/// `hello` sends (`connect.rs`, `node_facts`: the host's, the volumes it can hold and what it
/// builds), so a refresh never drops a capability the node has.
#[must_use]
pub fn builtin(probe: &Probe, facts: Arc<dyn FactsSource>) -> Handlers {
    Handlers::new()
        .with(command::FACTS, Arc::new(FactsCommand(facts)))
        .with(command::ENGINE_INFO, Arc::new(EngineInfo(probe.clone())))
        .with(command::DOCTOR, crate::doctor::handler(probe))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ever_one_node_proto::command::{Command, Outcome};

    use super::builtin;
    use crate::facts::Probe;

    /// A host with a kernel and no engine, under the temporary directory.
    fn host() -> (std::path::PathBuf, Probe) {
        let dir = std::env::temp_dir().join(format!("ever-one-commands-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(dir.join("proc/sys/kernel")).unwrap();
        std::fs::write(dir.join("proc/sys/kernel/osrelease"), "6.8.0\n").unwrap();
        let mut probe = Probe::at(&dir);
        probe.engine_socket = dir.join("no-engine.sock");
        (dir, probe)
    }

    fn command(name: &str, key: &str) -> Command {
        Command {
            id: format!("cmd_{key}"),
            key: key.into(),
            name: name.into(),
            payload: serde_json::Value::Null,
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        }
    }

    /// A `facts` command answers what the link's `hello` reports: the host's facts with what the
    /// node builds and the volumes it can hold, from the source the link reads
    /// (`connect::link_facts`). Read from the host alone, the answer would show a node without
    /// them. One keeps no command's answer: what would drop them from the node's target is the
    /// probe loop's `facts` event (`probes.rs`).
    #[tokio::test]
    async fn a_facts_command_answers_what_hello_reports() {
        use ever_one_node_proto::volume::{NodeDriver, VolumeFacts};

        let (dir, probe) = host();
        let build = serde_json::json!({ "engine": "buildkit", "slots": 2, "rootless": false });
        let volumes = VolumeFacts {
            drivers: vec![NodeDriver::Dir, NodeDriver::Image],
            encryption: true,
            io_limits: true,
        };
        // An engine given in this process, as the end-to-end tests' agents have: the probe reads
        // no engine here.
        let facts = crate::connect::link_facts(
            probe.clone(),
            true,
            Some(volumes.clone()),
            Some(build.clone()),
        );
        let hello = serde_json::to_value(facts.facts().await).unwrap();
        let outbox = Arc::new(crate::link::Outbox::new());
        let runtime = crate::link::Runtime::new(builtin(&probe, facts), outbox.clone());
        runtime.accept(command("facts", "k1")).await;
        let mut control = outbox.control_rx.lock().await;
        let ever_one_node_proto::Frame::Result(result) = control.recv().await.unwrap() else {
            panic!("a result");
        };
        let Outcome::Ok { value } = result.outcome else {
            panic!("facts answers: {:?}", result.outcome);
        };
        assert_eq!(
            (
                value["extra"].get("build"),
                value["extra"].get("volumes"),
                value["kernel"].as_str()
            ),
            (
                Some(&build),
                Some(&serde_json::to_value(&volumes).unwrap()),
                Some("6.8.0")
            ),
            "(what the node builds, the volumes it can hold, the host's kernel)"
        );
        assert_eq!(value["extra"], hello["extra"], "as `hello` reported");
        drop(control);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_builtin_commands_are_advertised_and_facts_answers() {
        let (dir, probe) = host();
        let handlers = builtin(&probe, Arc::new(probe.clone()));
        assert_eq!(handlers.names(), vec!["doctor", "engine.info", "facts"]);

        let outbox = std::sync::Arc::new(crate::link::Outbox::new());
        let runtime = crate::link::Runtime::new(handlers, outbox.clone());
        runtime.accept(command("facts", "k1")).await;
        runtime.accept(command("engine.info", "k2")).await;
        let mut control = outbox.control_rx.lock().await;
        let mut kernel = None;
        let mut engine_refused = false;
        for _ in 0..2 {
            let ever_one_node_proto::Frame::Result(result) = control.recv().await.unwrap() else {
                panic!("a result");
            };
            match (result.key.as_str(), result.outcome) {
                ("k1", Outcome::Ok { value }) => {
                    kernel = value["kernel"].as_str().map(str::to_owned);
                }
                ("k2", Outcome::Error { code, .. }) => {
                    engine_refused = code.as_str() == "not_found";
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(kernel.as_deref(), Some("6.8.0"));
        assert!(engine_refused, "no engine on this fixture");
        drop(control);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
