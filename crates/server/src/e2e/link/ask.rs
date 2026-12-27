//! H04: a node asks One for what only One holds on its own link, over the WebSocket and over the
//! long-poll fallback, and gets the answer of the handler a plugin registered.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::{AskHandler, NodeAsks, Outcome};
use ever_one_runner_agent::link::{
    AskError, Asker as _, Handlers, LinkConfig, Outbox, Runtime, Timing, Transport,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{base, host, link_mode, served_app, server, unique};

/// Answers with the asking server and the question.
struct Echo;

#[async_trait]
impl AskHandler for Echo {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        Outcome::Ok {
            value: json!({ "server": server, "asked": payload }),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_asks_one_over_either_transport() {
    let scratch = std::env::temp_dir().join(format!("one-ask-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    app.assembled
        .composition
        .host
        .resources()
        .get::<NodeAsks>()
        .unwrap()
        .add("test.echo", Arc::new(Echo));
    let mut owner = app.sign_in(&unique("ask")).await;
    for (transport, mode) in [
        (Transport::WebSocket, "ws"),
        (Transport::LongPoll, "long-poll"),
    ] {
        let (server_id, token) = server(&app, &mut owner).await;
        let runtime = Runtime::new(Handlers::new(), Arc::new(Outbox::new()));
        let cancel = CancellationToken::new();
        tokio::spawn(ever_one_runner_agent::link::run(
            LinkConfig {
                url: base(&app),
                token,
                boot: format!("boot-{}", ulid::Ulid::new()),
                role: ever_one_node_proto::frame::ROLE_NODE.to_owned(),
                transport,
                capabilities: BTreeMap::new(),
                facts: Arc::new(host(&scratch)),
                timing: Timing::default(),
                identity: None,
            },
            runtime.clone(),
            cancel.clone(),
        ));
        link_mode(&mut owner, &server_id, mode, 20).await;
        let mut answer = Err(AskError::Timeout);
        for _ in 0..crate::e2e::looks(100) {
            answer = runtime.ask("test.echo", json!({ "n": 1 })).await;
            if answer.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            answer,
            Ok(json!({ "server": server_id, "asked": { "n": 1 } })),
            "over {mode}"
        );
        // A kind no plugin answers is refused on this side, without asking.
        assert_eq!(
            runtime.ask("secret.values", json!({})).await,
            Err(AskError::NotAnswered("secret.values".into()))
        );
        cancel.cancel();
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
