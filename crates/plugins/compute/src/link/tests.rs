//! The link's session and the dispatcher against an in-memory transport, a fake store and a
//! paused clock (spec 025 A-H04-5, A-H04-16).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::command::{CommandResult, ErrorCode, Outcome};
use ever_one_node_proto::frame::{Bye, Drops, Hello, LogBatch, LogLine, MetricBatch, Ping, Stream};
use ever_one_node_proto::{
    Answer, CommandError, CommandRequest, Facts, Frame, NodeDispatcher, NodeSink, NodeSinks,
    PING_EVERY_MS, SILENT_AFTER_MS,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Dispatcher, DownTx, Hub, LinkStore, UpRx, serve};

/// One's sending half: frames reach the test's "agent" with the moment they were sent.
struct MemDown(mpsc::Sender<(Instant, Frame)>);

#[async_trait]
impl DownTx for MemDown {
    async fn send(&mut self, frame: &Frame) -> Result<(), String> {
        self.0
            .send((Instant::now(), frame.clone()))
            .await
            .map_err(|_| "the agent is gone".to_owned())
    }

    async fn close(&mut self) {}
}

struct MemUp(mpsc::Receiver<Frame>);

#[async_trait]
impl UpRx for MemUp {
    async fn recv(&mut self) -> Result<Option<Frame>, String> {
        Ok(self.0.recv().await)
    }
}

/// Storage that records what the link asked of it.
#[derive(Default)]
struct FakeStore {
    refuse: AtomicBool,
    admitted: Mutex<Vec<(String, String)>>,
    closed: Mutex<Vec<(String, bool)>>,
    seen: AtomicUsize,
}

#[async_trait]
impl LinkStore for FakeStore {
    async fn admit(&self, server: &str, hello: &Hello, mode: &str) -> Result<&'static str, Bye> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(Bye::new(Bye::REPLACED, "another agent"));
        }
        self.admitted
            .lock()
            .unwrap()
            .push((server.to_owned(), format!("{}:{mode}", hello.boot)));
        Ok(ever_one_node_proto::frame::IDENTITY_TOKEN)
    }

    async fn seen(&self, _server: &str) -> Option<Bye> {
        self.seen.fetch_add(1, Ordering::SeqCst);
        None
    }

    async fn closed(&self, server: &str, _boot: &str, clean: bool, _reason: &str) {
        self.closed.lock().unwrap().push((server.to_owned(), clean));
    }
}

/// The test's end of a link: it plays the agent.
struct Agent {
    up: mpsc::Sender<Frame>,
    down: mpsc::Receiver<(Instant, Frame)>,
    task: tokio::task::JoinHandle<()>,
}

impl Agent {
    async fn next(&mut self) -> (Instant, Frame) {
        self.down.recv().await.expect("One's end is open")
    }

    async fn next_command(&mut self) -> ever_one_node_proto::Command {
        loop {
            if let (_, Frame::Command(command)) = self.next().await {
                return command;
            }
        }
    }

    async fn answer(&self, command: &ever_one_node_proto::Command, outcome: Outcome) {
        self.up
            .send(Frame::Result(CommandResult {
                id: command.id.clone(),
                key: command.key.clone(),
                outcome,
                principal: command.principal.clone(),
                replayed: false,
            }))
            .await
            .unwrap();
    }
}

fn hello(boot: &str, commands: &[&str]) -> Frame {
    Frame::Hello(Box::new(Hello {
        protocols: vec![1],
        agent_version: "0.1.0".into(),
        boot: boot.into(),
        role: "node".into(),
        commands: commands.iter().map(|c| (*c).to_owned()).collect(),
        capabilities: std::collections::BTreeMap::new(),
        facts: Facts::default(),
        dropped: Drops::default(),
        certificate: None,
        proof: None,
        proof_at_ms: None,
    }))
}

fn connect(hub: &Arc<Hub>, store: &Arc<FakeStore>, server: &str) -> Agent {
    let (up, from_agent) = mpsc::channel(256);
    let (to_agent, down) = mpsc::channel(256);
    let task = tokio::spawn(serve(
        hub.clone(),
        store.clone() as Arc<dyn LinkStore>,
        server.to_owned(),
        MemDown(to_agent),
        MemUp(from_agent),
    ));
    Agent { up, down, task }
}

/// A linked agent that advertises `commands`.
async fn linked(hub: &Arc<Hub>, store: &Arc<FakeStore>, server: &str, commands: &[&str]) -> Agent {
    let mut agent = connect(hub, store, server);
    agent.up.send(hello("boot-1", commands)).await.unwrap();
    let (_, welcome) = agent.next().await;
    let Frame::Welcome(welcome) = welcome else {
        panic!("welcome first, not {welcome:?}");
    };
    assert_eq!((welcome.protocol, welcome.server.as_str()), (1, server));
    assert_eq!(welcome.ping_every_ms, PING_EVERY_MS);
    assert_eq!(welcome.silent_after_ms, SILENT_AFTER_MS);
    agent
}

#[derive(Default)]
struct Counting {
    lines: AtomicUsize,
    samples: AtomicUsize,
    events: AtomicUsize,
}

impl NodeSink for Counting {
    fn event(&self, _server: &str, _event: &ever_one_node_proto::frame::Event) {
        self.events.fetch_add(1, Ordering::SeqCst);
    }

    fn logs(&self, _server: &str, batch: &LogBatch) {
        self.lines.fetch_add(batch.lines.len(), Ordering::SeqCst);
    }

    fn metrics(&self, _server: &str, batch: &MetricBatch) {
        self.samples
            .fetch_add(batch.samples.len(), Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn a_command_goes_down_the_link_and_its_result_comes_back() {
    let hub = Hub::new(NodeSinks::new());
    let store = Arc::new(FakeStore::default());
    let dispatcher = Dispatcher(hub.clone());
    // No link: unreachable, and the caller may send the same key again later.
    let request = || CommandRequest::new("facts", json!({}), "k1").on_behalf_of("acc_1");
    let offline = dispatcher.send("srv_1", request()).await.unwrap_err();
    assert_eq!(offline, CommandError::Unreachable("srv_1".into()));
    assert!(offline.retryable());

    let mut agent = linked(&hub, &store, "srv_1", &["facts"]).await;
    assert_eq!(
        store.admitted.lock().unwrap().as_slice(),
        [("srv_1".to_owned(), "boot-1:ws".to_owned())]
    );
    let link = dispatcher.link("srv_1").await.unwrap().unwrap();
    assert_eq!(
        (link.mode.as_str(), link.commands.as_slice()),
        ("ws", ["facts".to_owned()].as_slice())
    );

    let sending = tokio::spawn({
        let hub = hub.clone();
        async move { Dispatcher(hub).send("srv_1", request()).await }
    });
    let command = agent.next_command().await;
    assert_eq!(
        (command.name.as_str(), command.key.as_str()),
        ("facts", "k1")
    );
    assert_eq!(command.principal.as_deref(), Some("acc_1"));
    assert!(
        command.expires_at_ms.is_some(),
        "every command carries an expiry"
    );
    agent
        .answer(
            &command,
            Outcome::Ok {
                value: json!({ "cpus": 4 }),
            },
        )
        .await;
    assert_eq!(
        sending.await.unwrap(),
        Ok(Answer::Done {
            value: json!({ "cpus": 4 }),
            replayed: false
        })
    );

    // A command the agent did not advertise is never sent.
    let unsupported = dispatcher
        .send("srv_1", CommandRequest::new("apply", json!({}), "k2"))
        .await;
    assert_eq!(unsupported, Err(CommandError::Unsupported("apply".into())));
    // A refusal by the agent reaches the caller with its code.
    let sending = tokio::spawn({
        let hub = hub.clone();
        async move {
            Dispatcher(hub)
                .send("srv_1", CommandRequest::new("facts", json!({}), "k3"))
                .await
        }
    });
    let command = agent.next_command().await;
    agent
        .answer(&command, Outcome::error(ErrorCode::FAILED, "disk on fire"))
        .await;
    let refused = sending.await.unwrap().unwrap_err();
    assert!(
        matches!(&refused, CommandError::Refused { code, message, .. } if code == "failed" && message == "disk on fire"),
        "{refused:?}"
    );
    agent.task.abort();
}

/// H04: One says in `welcome` which asks it answers; an ask is answered by its kind's handler
/// on the asking link, with the asking server; an unknown kind is refused; past eight at once an
/// ask is busy.
#[tokio::test(start_paused = true)]
async fn an_ask_is_answered_on_the_asking_link() {
    /// Answers with what it was asked; a `slow` ask waits for the test's permit.
    struct Echo(tokio::sync::Semaphore);

    #[async_trait]
    impl ever_one_node_proto::AskHandler for Echo {
        async fn answer(&self, server: &str, payload: &serde_json::Value) -> Outcome {
            if payload["slow"] == true {
                let _permit = self.0.acquire().await;
            }
            Outcome::Ok {
                value: json!({ "server": server, "asked": payload }),
            }
        }
    }

    async fn reply(agent: &mut Agent) -> ever_one_node_proto::Reply {
        loop {
            if let (_, Frame::Reply(reply)) = agent.next().await {
                return reply;
            }
        }
    }

    fn ask(id: &str, kind: &str, payload: serde_json::Value) -> Frame {
        Frame::Ask(ever_one_node_proto::Ask {
            id: id.into(),
            kind: kind.into(),
            payload,
        })
    }

    let hub = Hub::new(NodeSinks::new());
    let asks = ever_one_node_proto::NodeAsks::new();
    let echo = Arc::new(Echo(tokio::sync::Semaphore::new(0)));
    asks.add("test.echo", echo.clone());
    hub.set_asks(asks);
    let store = Arc::new(FakeStore::default());
    let mut agent = connect(&hub, &store, "srv_1");
    agent.up.send(hello("boot-1", &[])).await.unwrap();
    let (_, Frame::Welcome(welcome)) = agent.next().await else {
        panic!("welcome first");
    };
    assert_eq!(welcome.asks, ["test.echo"]);

    agent
        .up
        .send(ask("a1", "test.echo", json!({ "x": 1 })))
        .await
        .unwrap();
    let answered = reply(&mut agent).await;
    assert_eq!(answered.id, "a1");
    assert_eq!(
        answered.outcome,
        Outcome::Ok {
            value: json!({ "server": "srv_1", "asked": { "x": 1 } })
        }
    );

    agent
        .up
        .send(ask("a2", "secret.values", json!({})))
        .await
        .unwrap();
    let refused = reply(&mut agent).await;
    assert!(
        matches!(&refused.outcome, Outcome::Error { code, .. } if code.as_str() == ErrorCode::UNSUPPORTED),
        "{:?}",
        refused.outcome
    );

    // Eight slow asks are being answered; the ninth is busy at once.
    for n in 0..8 {
        agent
            .up
            .send(ask(&format!("s{n}"), "test.echo", json!({ "slow": true })))
            .await
            .unwrap();
    }
    agent
        .up
        .send(ask("s8", "test.echo", json!({ "slow": true })))
        .await
        .unwrap();
    let busy = reply(&mut agent).await;
    assert_eq!(busy.id, "s8");
    assert!(
        matches!(&busy.outcome, Outcome::Error { code, .. } if code.as_str() == ErrorCode::BUSY),
        "{:?}",
        busy.outcome
    );
    echo.0.add_permits(8);
    let mut done = Vec::new();
    for _ in 0..8 {
        done.push(reply(&mut agent).await.id);
    }
    done.sort();
    assert_eq!(done, (0..8).map(|n| format!("s{n}")).collect::<Vec<_>>());
    agent.task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_command_without_an_answer_times_out_and_a_closed_link_is_unreachable() {
    let hub = Hub::new(NodeSinks::new());
    let store = Arc::new(FakeStore::default());
    let mut agent = linked(&hub, &store, "srv_1", &["facts"]).await;
    // The agent keeps the link alive and never answers.
    let pinger = tokio::spawn({
        let up = agent.up.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if up.send(Frame::Ping(Ping::default())).await.is_err() {
                    return;
                }
            }
        }
    });
    let started = Instant::now();
    let request =
        CommandRequest::new("facts", json!({}), "k1").with_timeout(Duration::from_secs(20));
    let timed_out = Dispatcher(hub.clone()).send("srv_1", request).await;
    assert_eq!(timed_out, Err(CommandError::TimedOut("srv_1".into())));
    assert_eq!(started.elapsed(), Duration::from_secs(20));
    let _ = agent.next_command().await;
    pinger.abort();

    // The link closes while a command is out: the caller learns at once, not at its timeout.
    let sending = tokio::spawn({
        let hub = hub.clone();
        async move {
            Dispatcher(hub)
                .send("srv_1", CommandRequest::new("facts", json!({}), "k2"))
                .await
        }
    });
    let _ = agent.next_command().await;
    agent
        .up
        .send(Frame::Bye(Bye::new(Bye::SHUTDOWN, "")))
        .await
        .unwrap();
    assert_eq!(
        sending.await.unwrap(),
        Err(CommandError::Unreachable("srv_1".into()))
    );
    agent.task.await.unwrap();
    // A clean goodbye is recorded as the agent process having ended.
    assert_eq!(
        store.closed.lock().unwrap().as_slice(),
        [("srv_1".to_owned(), true)]
    );
    assert!(hub.get("srv_1").is_none());
}

#[tokio::test(start_paused = true)]
async fn one_sends_a_frame_at_least_every_5_s_and_notices_a_silent_agent_within_15_s() {
    let hub = Hub::new(NodeSinks::new());
    let store = Arc::new(FakeStore::default());
    let mut agent = linked(&hub, &store, "srv_1", &[]).await;
    // While the agent pings, One pings too, at least every 5 s, and the link stays up.
    let started = Instant::now();
    let mut last = started;
    let mut tick = tokio::time::interval(Duration::from_millis(PING_EVERY_MS));
    let mut frames = 0;
    while started.elapsed() < Duration::from_secs(60) {
        tokio::select! {
            _ = tick.tick() => agent.up.send(Frame::Ping(Ping::default())).await.unwrap(),
            got = agent.next() => {
                let (at, frame) = got;
                assert!(matches!(frame, Frame::Ping(_)), "{frame:?}");
                assert!(at - last <= Duration::from_millis(PING_EVERY_MS), "a gap of {:?}", at - last);
                last = at;
                frames += 1;
            }
        }
    }
    assert!(frames >= 11, "{frames} frames in a minute");
    assert!(hub.get("srv_1").is_some());
    assert!(
        store.seen.load(Ordering::SeqCst) >= 3,
        "liveness is recorded while the link is up"
    );

    // The agent falls silent (its socket stays open): noticed within 15 s, link gone, offline.
    let silent_since = Instant::now();
    (&mut agent.task).await.unwrap();
    let noticed = silent_since.elapsed();
    assert!(
        noticed <= Duration::from_millis(SILENT_AFTER_MS) && noticed >= Duration::from_secs(10),
        "noticed after {noticed:?}"
    );
    assert!(hub.get("srv_1").is_none());
    assert_eq!(
        store.closed.lock().unwrap().as_slice(),
        [("srv_1".to_owned(), false)]
    );
}

#[tokio::test(start_paused = true)]
async fn batches_reach_the_sinks_while_commands_flow_and_drops_are_counted() {
    let sinks = NodeSinks::new();
    let counting = Arc::new(Counting::default());
    sinks.add(counting.clone());
    let hub = Hub::new(sinks);
    let store = Arc::new(FakeStore::default());
    let mut agent = linked(&hub, &store, "srv_1", &["facts"]).await;

    let sending = tokio::spawn({
        let hub = hub.clone();
        async move {
            Dispatcher(hub)
                .send("srv_1", CommandRequest::new("facts", json!({}), "k1"))
                .await
        }
    });
    let command = agent.next_command().await;
    // Logs, metrics and an event arrive while the command is out.
    for seq in 1..=3 {
        agent
            .up
            .send(Frame::Logs(LogBatch {
                seq,
                dropped: u64::from(seq == 3) * 7,
                lines: vec![
                    LogLine {
                        at_ms: 1,
                        source: "c1".into(),
                        stream: Stream::Stdout,
                        text: "a".into(),
                        workload: None,
                    },
                    LogLine {
                        at_ms: 2,
                        source: "c1".into(),
                        stream: Stream::Stderr,
                        text: "b".into(),
                        workload: None,
                    },
                ],
            }))
            .await
            .unwrap();
    }
    agent
        .up
        .send(Frame::Metrics(MetricBatch {
            seq: 1,
            dropped: 2,
            samples: vec![ever_one_node_proto::frame::Sample {
                at_ms: 1,
                name: "cpu_millis".into(),
                subject: String::new(),
                value: 12.5,
                labels: std::collections::BTreeMap::new(),
                minute: None,
            }],
            traffic: Vec::new(),
        }))
        .await
        .unwrap();
    agent
        .up
        .send(Frame::Event(ever_one_node_proto::frame::Event {
            kind: "oom".into(),
            at_ms: 1,
            task: None,
            data: json!({ "container": "c1" }),
        }))
        .await
        .unwrap();
    agent
        .answer(&command, Outcome::Ok { value: json!(1) })
        .await;
    assert!(sending.await.unwrap().is_ok());
    assert_eq!(counting.lines.load(Ordering::SeqCst), 6);
    assert_eq!(counting.samples.load(Ordering::SeqCst), 1);
    assert_eq!(counting.events.load(Ordering::SeqCst), 1);
    // The drop counters the agent reported are exposed on the link.
    let link = Dispatcher(hub.clone())
        .link("srv_1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((link.dropped_logs, link.dropped_metrics), (7, 2));
    agent.task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_refuses_a_command_as_busy_instead_of_growing() {
    let hub = Hub::new(NodeSinks::new());
    let store = Arc::new(FakeStore::default());
    // An agent that reads nothing after `welcome`: its channel holds 256 frames, One's queue 64.
    let agent = linked(&hub, &store, "srv_1", &["facts"]).await;
    let mut busy = 0;
    let mut waiting = Vec::new();
    for n in 0..400 {
        let hub = hub.clone();
        waiting.push(tokio::spawn(async move {
            Dispatcher(hub)
                .send(
                    "srv_1",
                    CommandRequest::new("facts", json!({}), format!("k{n}"))
                        .with_timeout(Duration::from_secs(1)),
                )
                .await
        }));
    }
    for sent in waiting {
        match sent.await.unwrap() {
            Err(CommandError::Refused { code, .. }) => {
                assert_eq!(code, ErrorCode::BUSY);
                busy += 1;
            }
            Err(CommandError::TimedOut(_) | CommandError::Unreachable(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(busy > 0, "some commands were refused as busy");
    // Known-good control: a link that is read takes a command at once.
    drop(agent);
    let hub = Hub::new(NodeSinks::new());
    let mut agent = linked(&hub, &store, "srv_2", &["facts"]).await;
    let sending = tokio::spawn({
        let hub = hub.clone();
        async move {
            Dispatcher(hub)
                .send("srv_2", CommandRequest::new("facts", json!({}), "k"))
                .await
        }
    });
    let command = agent.next_command().await;
    agent
        .answer(&command, Outcome::Ok { value: json!(1) })
        .await;
    assert!(sending.await.unwrap().is_ok());
    agent.task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_second_agent_is_refused_and_frames_that_do_not_travel_up_end_the_link() {
    let hub = Hub::new(NodeSinks::new());
    let store = Arc::new(FakeStore::default());
    // The store refuses (another agent process holds the server): `bye`, no link.
    store.refuse.store(true, Ordering::SeqCst);
    let mut refused = connect(&hub, &store, "srv_1");
    refused.up.send(hello("boot-2", &[])).await.unwrap();
    let (_, frame) = refused.next().await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::REPLACED),
        "{frame:?}"
    );
    refused.task.await.unwrap();
    assert!(hub.get("srv_1").is_none());
    store.refuse.store(false, Ordering::SeqCst);

    // No shared protocol version: `bye version`.
    let mut old = connect(&hub, &store, "srv_1");
    let Frame::Hello(mut newer) = hello("boot-1", &[]) else {
        unreachable!()
    };
    newer.protocols = vec![9];
    old.up.send(Frame::Hello(newer)).await.unwrap();
    let (_, frame) = old.next().await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::VERSION),
        "{frame:?}"
    );

    // Anything but `hello` first: closed without a word.
    let mut rude = connect(&hub, &store, "srv_1");
    rude.up.send(Frame::Ping(Ping::default())).await.unwrap();
    rude.task.await.unwrap();
    assert!(rude.down.recv().await.is_none());

    // An agent never sends a command: the link ends with `bye protocol`.
    let mut agent = linked(&hub, &store, "srv_1", &[]).await;
    agent
        .up
        .send(Frame::Command(ever_one_node_proto::Command {
            id: "cmd_x".into(),
            key: "k".into(),
            name: "facts".into(),
            payload: json!({}),
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        }))
        .await
        .unwrap();
    let mut said = None;
    while let Some((_, frame)) = agent.down.recv().await {
        if let Frame::Bye(bye) = frame {
            said = Some(bye.code);
        }
    }
    assert_eq!(said.as_deref(), Some(Bye::PROTOCOL));
    assert!(hub.get("srv_1").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_new_link_of_the_same_server_replaces_the_old_one() {
    let hub = Hub::new(NodeSinks::new());
    let store = Arc::new(FakeStore::default());
    let mut first = linked(&hub, &store, "srv_1", &["facts"]).await;
    let mut second = linked(&hub, &store, "srv_1", &["facts", "observe"]).await;
    // The first is told why and ends; the second is the server's link.
    let mut said = None;
    while let Some((_, frame)) = first.down.recv().await {
        if let Frame::Bye(bye) = frame {
            said = Some(bye.code);
        }
    }
    assert_eq!(said.as_deref(), Some(Bye::REPLACED));
    first.task.await.unwrap();
    let link = Dispatcher(hub.clone())
        .link("srv_1")
        .await
        .unwrap()
        .unwrap();
    assert!(link.supports("observe"));
    // The replaced link's end does not mark the server offline.
    assert!(store.closed.lock().unwrap().is_empty());
    let sending = tokio::spawn({
        let hub = hub.clone();
        async move {
            Dispatcher(hub)
                .send("srv_1", CommandRequest::new("observe", json!({}), "k"))
                .await
        }
    });
    let command = second.next_command().await;
    second
        .answer(&command, Outcome::Ok { value: json!(1) })
        .await;
    assert!(sending.await.unwrap().is_ok());
    second.task.abort();
}

/// Spec 025: a server adopted as one machine that links from another (its cloud
/// metadata's instance id) is named a mismatch; the same machine, a server not adopted or a node
/// without metadata is not.
#[test]
fn a_node_from_another_machine_than_its_server_is_a_mismatch() {
    let mut facts = Facts::default();
    assert!(
        super::ref_mismatch("srv_1", Some("i-1"), &facts).is_none(),
        "no metadata"
    );
    facts.cloud = Some(ever_one_node_proto::facts::Cloud {
        provider: "aws".into(),
        zone: Some("eu-central-1b".into()),
        instance_type: Some("t3.medium".into()),
        instance_id: Some("i-1".into()),
        ..Default::default()
    });
    assert!(
        super::ref_mismatch("srv_1", Some("i-1"), &facts).is_none(),
        "the same machine"
    );
    assert!(
        super::ref_mismatch("srv_1", None, &facts).is_none(),
        "not adopted"
    );
    let event = super::ref_mismatch("srv_1", Some("i-2"), &facts).unwrap();
    assert_eq!(
        (
            &event["instance_id"],
            &event["provider_ref"],
            &event["server"]
        ),
        (&json!("i-1"), &json!("i-2"), &json!("srv_1"))
    );
    // Its zone and machine type become Ever One's labels.
    let labels = crate::labels::cloud(Some(&serde_json::to_value(&facts).unwrap()));
    assert_eq!(labels["ever.zone"], "eu-central-1b");
    assert_eq!(labels["ever.instance-type"], "t3.medium");
}
