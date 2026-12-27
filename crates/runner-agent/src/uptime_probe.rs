//! `probe.run` (spec 037 / H16, decision 30): one run of an uptime check from the node, inside the
//! workspace's own network, through `crates/outbound::probe` at the private reach (any address but
//! link-local and metadata ones, plain http allowed). The payload is `{ "check": { "kind", "config"
//! }, "timeout_s" }` and never carries a secret (no headers); the answer is the run's outcome. The
//! run's errors are coarse reasons, never an address or a body.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_outbound::probe::{Reach, Target};

use crate::link::CommandHandler;

/// The longest a run waits, in seconds.
pub const MAX_TIMEOUT_S: u64 = 30;

/// The handler.
pub struct ProbeRun;

#[async_trait]
impl CommandHandler for ProbeRun {
    async fn handle(&self, command: &Command) -> Outcome {
        let payload = &command.payload;
        let Some(check) = payload.get("check") else {
            return Outcome::error(ErrorCode::INVALID, "the payload names a check");
        };
        let target: Target = match serde_json::from_value(check.clone()) {
            Ok(t) => t,
            Err(e) => return Outcome::error(ErrorCode::INVALID, format!("the check: {e}")),
        };
        if let Err(e) = ever_one_outbound::probe::check(&target, Reach::Private) {
            return Outcome::error(ErrorCode::INVALID, e);
        }
        let timeout = payload
            .get("timeout_s")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(10)
            .clamp(1, MAX_TIMEOUT_S);
        let outcome = ever_one_outbound::probe::run(
            &target,
            &BTreeMap::new(),
            Reach::Private,
            Duration::from_secs(timeout),
        )
        .await;
        match serde_json::to_value(outcome) {
            Ok(value) => Outcome::Ok { value },
            Err(e) => Outcome::error(ErrorCode::FAILED, e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::command::{Command, Outcome};
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::ProbeRun;
    use crate::link::CommandHandler as _;

    fn command(payload: serde_json::Value) -> Command {
        let mut wire = json!({
            "id": "cmd_1", "name": "probe.run", "key": "k1", "expires_at_ms": u64::MAX,
        });
        wire["payload"] = payload;
        serde_json::from_value(wire).unwrap()
    }

    #[tokio::test]
    async fn a_node_runs_a_check_inside_its_network_and_never_a_metadata_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut ask = [0u8; 1024];
                let _ = stream.read(&mut ask).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        let ok = ProbeRun
            .handle(&command(json!({
                "check": { "kind": "http", "config": { "url": format!("http://127.0.0.1:{port}/") } },
                "timeout_s": 5,
            })))
            .await;
        let Outcome::Ok { value } = ok else {
            panic!("{ok:?}")
        };
        assert_eq!(
            (value["ok"].as_bool(), value["status"].as_u64()),
            (Some(true), Some(204))
        );
        let metadata = ProbeRun
            .handle(&command(json!({
                "check": { "kind": "tcp", "config": { "host": "169.254.169.254", "port": 80 } },
            })))
            .await;
        assert!(matches!(metadata, Outcome::Error { .. }), "{metadata:?}");
        let bad = ProbeRun.handle(&command(json!({ "timeout_s": 5 }))).await;
        assert!(matches!(bad, Outcome::Error { .. }), "{bad:?}");
    }
}
