//! The session against an in-memory transport and a paused clock (spec 025 A-H04-5, A-H04-16).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::frame::{Bye, LogLine, Ping, Stream, Welcome};
use ever_one_node_proto::{Facts, Frame, PING_EVERY_MS, SILENT_AFTER_MS, TaskState};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    Backoff, End, FrameRx, FrameTx, HandlerFn, Handlers, LinkConfig, Outbox, Runtime, Timing,
    Transport, WireError, session,
};

/// The agent's sending half: frames reach "One" with the moment they were sent. While the gate
/// is shut a send does not finish, as on a connection whose peer stopped reading.
struct MemTx {
    to_one: mpsc::Sender<(Instant, Frame)>,
    open: watch::Receiver<bool>,
}

#[async_trait]
impl FrameTx for MemTx {
    async fn send(&mut self, frames: &[Frame]) -> Result<(), WireError> {
        while !*self.open.borrow() {
            self.open
                .changed()
                .await
                .map_err(|_| WireError("gate gone".into()))?;
        }
        for frame in frames {
            self.to_one
                .try_send((Instant::now(), frame.clone()))
                .map_err(|_| WireError("One is gone".into()))?;
        }
        Ok(())
    }

    async fn close(&mut self) {}
}

struct MemRx(mpsc::Receiver<Frame>);

#[async_trait]
impl FrameRx for MemRx {
    async fn recv(&mut self) -> Result<Option<Frame>, WireError> {
        Ok(self.0.recv().await)
    }
}

/// The test's end of the link: it plays One.
struct One {
    down: mpsc::Sender<Frame>,
    up: mpsc::Receiver<(Instant, Frame)>,
    gate: watch::Sender<bool>,
    /// Events read past while waiting for a result.
    events: Vec<ever_one_node_proto::frame::Event>,
}

impl One {
    async fn next(&mut self) -> (Instant, Frame) {
        self.up.recv().await.expect("the agent's end is open")
    }

    /// The next frame that is not a ping.
    async fn next_real(&mut self) -> Frame {
        loop {
            let (_, frame) = self.next().await;
            if !matches!(frame, Frame::Ping(_)) {
                return frame;
            }
        }
    }

    async fn welcome(&mut self) {
        let (_, hello) = self.next().await;
        assert!(matches!(hello, Frame::Hello(_)), "{hello:?}");
        self.down
            .send(Frame::Welcome(Welcome {
                protocol: 1,
                server: "srv_test".into(),
                replica: None,
                ping_every_ms: PING_EVERY_MS,
                silent_after_ms: SILENT_AFTER_MS,
                now_ms: 0,
                identity: None,
                asks: vec!["test.echo".into()],
            }))
            .await
            .unwrap();
    }

    async fn command(&self, id: &str, key: &str, name: &str, expires_at_ms: Option<u64>) {
        self.down
            .send(Frame::Command(Command {
                id: id.into(),
                key: key.into(),
                name: name.into(),
                payload: json!({}),
                expires_at_ms,
                principal: Some("acc_1".into()),
                plan: None,
                sig: None,
            }))
            .await
            .unwrap();
    }
}

fn wire() -> (MemTx, MemRx, One) {
    // Roomy: a test reads what it needs and leaves the rest.
    let (to_one, up) = mpsc::channel(10_000);
    let (down, from_one) = mpsc::channel(64);
    let (gate, open) = watch::channel(true);
    (
        MemTx { to_one, open },
        MemRx(from_one),
        One {
            down,
            up,
            gate,
            events: Vec::new(),
        },
    )
}

struct NoFacts;

#[async_trait]
impl crate::facts::FactsSource for NoFacts {
    async fn facts(&self) -> Facts {
        Facts::default()
    }
}

fn config() -> LinkConfig {
    LinkConfig {
        url: "http://one.test".into(),
        token: "token".into(),
        boot: "boot-1".into(),
        role: "node".into(),
        transport: Transport::WebSocket,
        capabilities: BTreeMap::new(),
        facts: Arc::new(NoFacts),
        timing: Timing::default(),
        identity: None,
    }
}

/// A runtime whose `echo` command counts its runs and answers its key.
fn runtime(outbox: Outbox) -> (Arc<Runtime>, Arc<AtomicUsize>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    let handlers = Handlers::new()
        .with(
            "echo",
            Arc::new(HandlerFn(move |command: Command| {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Outcome::Ok {
                        value: json!({ "key": command.key }),
                    }
                }
            })),
        )
        .with(
            "crash",
            Arc::new(HandlerFn(|_: Command| async {
                assert!(Value::Null.is_object(), "a handler that panics");
                Outcome::Ok { value: Value::Null }
            })),
        )
        .with(
            "signer",
            Arc::new(HandlerFn(|_: Command| async {
                Outcome::Ok {
                    value: json!({ "signed": super::signed_under() }),
                }
            })),
        );
    (Runtime::new(handlers, Arc::new(outbox)), runs)
}

fn start(
    runtime: &Arc<Runtime>,
    cancel: &CancellationToken,
) -> (tokio::task::JoinHandle<End>, One) {
    let (tx, rx, one) = wire();
    let (runtime, cancel) = (runtime.clone(), cancel.clone());
    let task =
        tokio::spawn(async move { session(tx, rx, &config(), &runtime, &cancel, None).await });
    (task, one)
}

fn result_of(frame: Frame) -> (String, Outcome, bool) {
    let Frame::Result(result) = frame else {
        panic!("a result, not {frame:?}");
    };
    assert_eq!(
        result.principal.as_deref(),
        Some("acc_1"),
        "the principal is echoed"
    );
    (result.id, result.outcome, result.replayed)
}

#[tokio::test(start_paused = true)]
async fn hello_advertises_the_handlers_and_a_command_gets_its_result() {
    let (runtime, runs) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (tx, rx, mut one) = wire();
    let task = {
        let (runtime, cancel) = (runtime.clone(), cancel.clone());
        tokio::spawn(async move { session(tx, rx, &config(), &runtime, &cancel, None).await })
    };
    let (_, hello) = one.next().await;
    let Frame::Hello(hello) = hello else {
        panic!("hello first");
    };
    assert_eq!(hello.protocols, vec![1]);
    assert_eq!(
        hello.commands,
        ["crash", "echo", "signer", "task.clean", "task.status"].map(str::to_owned)
    );
    assert_eq!(
        (hello.boot.as_str(), hello.role.as_str()),
        ("boot-1", "node")
    );
    one.down
        .send(Frame::Welcome(Welcome {
            protocol: 1,
            server: "srv_test".into(),
            replica: None,
            ping_every_ms: PING_EVERY_MS,
            silent_after_ms: SILENT_AFTER_MS,
            now_ms: 0,
            identity: None,
            asks: Vec::new(),
        }))
        .await
        .unwrap();

    one.command("cmd_1", "k1", "echo", None).await;
    let (id, outcome, replayed) = result_of(one.next_real().await);
    assert_eq!(id, "cmd_1");
    assert_eq!(
        outcome,
        Outcome::Ok {
            value: json!({ "key": "k1" })
        }
    );
    assert!(!replayed);

    // The same key again: answered from the record, the handler does not run twice.
    one.command("cmd_2", "k1", "echo", None).await;
    let (id, outcome, replayed) = result_of(one.next_real().await);
    assert_eq!((id.as_str(), replayed), ("cmd_2", true));
    assert_eq!(
        outcome,
        Outcome::Ok {
            value: json!({ "key": "k1" })
        }
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // Known-good control: another key runs.
    one.command("cmd_3", "k2", "echo", None).await;
    let _ = one.next_real().await;
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    cancel.cancel();
    assert_eq!(task.await.unwrap(), End::Cancelled);
    // A clean stop says goodbye.
    let mut said_bye = false;
    while let Ok((_, frame)) = one.up.try_recv() {
        said_bye |= matches!(&frame, Frame::Bye(bye) if bye.code == Bye::SHUTDOWN);
    }
    assert!(said_bye);
}

/// H04: the agent asks One on its own link and gets the reply; a kind One did not list in `welcome`
/// is never sent; a refusal is the caller's error; an ask nobody answers times out.
#[tokio::test(start_paused = true)]
async fn an_ask_gets_ones_reply_on_the_same_link() {
    use super::{AskError, Asker as _};

    let (runtime, _) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let ask = |payload: Value| {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.ask("test.echo", payload).await })
    };
    let next_ask = |frame: Frame| {
        let Frame::Ask(ask) = frame else {
            panic!("an ask, not {frame:?}");
        };
        ask
    };

    let asking = ask(json!({ "x": 1 }));
    let sent = next_ask(one.next_real().await);
    assert_eq!(
        (sent.kind.as_str(), &sent.payload),
        ("test.echo", &json!({ "x": 1 }))
    );
    one.down
        .send(Frame::Reply(ever_one_node_proto::Reply {
            id: sent.id,
            outcome: Outcome::Ok {
                value: json!({ "y": 2 }),
            },
        }))
        .await
        .unwrap();
    assert_eq!(asking.await.unwrap(), Ok(json!({ "y": 2 })));

    // A kind One did not list: refused here, nothing sent.
    assert_eq!(
        runtime.ask("secret.values", json!({})).await,
        Err(AskError::NotAnswered("secret.values".into()))
    );

    // One refuses.
    let asking = ask(json!({}));
    let sent = next_ask(one.next_real().await);
    one.down
        .send(Frame::Reply(ever_one_node_proto::Reply {
            id: sent.id,
            outcome: Outcome::error("forbidden", "not this node's"),
        }))
        .await
        .unwrap();
    assert!(
        matches!(asking.await.unwrap(), Err(AskError::Refused { code, .. }) if code == "forbidden")
    );

    // Nobody answers.
    let asking = ask(json!({}));
    let _ = next_ask(one.next_real().await);
    assert_eq!(asking.await.unwrap(), Err(AskError::Timeout));

    cancel.cancel();
    let _ = task.await;
}

/// The permission layer refuses before the handler runs, says why, and writes the refusal with its
/// reason to the audit file; an allowed command runs (the control).
#[tokio::test(start_paused = true)]
async fn the_permission_layer_refuses_before_a_handler_runs_and_audits_why() {
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    let handlers = Handlers::new().with(
        "files.write",
        Arc::new(HandlerFn(move |_: Command| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Outcome::Ok { value: Value::Null }
            }
        })),
    );
    let runtime = Runtime::new(handlers, Arc::new(Outbox::new()));
    let dir = std::env::temp_dir().join(format!("ever-one-link-perms-{}", ulid::Ulid::new()));
    runtime.set_audit(Arc::new(crate::audit::Audit::at(Some(&dir))));
    runtime.set_permissions(Arc::new(crate::permissions::Permissions::new(
        Arc::new(crate::policy::Policy::default()),
        None,
    )));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let write = |id: &str, path: &str| Command {
        id: id.into(),
        key: format!("key-{id}"),
        name: "files.write".into(),
        payload: json!({ "path": path }),
        expires_at_ms: None,
        principal: Some("acc_1".into()),
        plan: None,
        sig: None,
    };
    one.down
        .send(Frame::Command(write("cmd_1", "/etc/shadow")))
        .await
        .unwrap();
    let (_, outcome, _) = result_of(one.next_real().await);
    let Outcome::Error { code, message, .. } = outcome else {
        panic!("a refusal, not {outcome:?}");
    };
    assert_eq!(code.0, ErrorCode::FORBIDDEN);
    assert!(message.contains("/etc/shadow"), "{message}");
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the handler never ran");
    one.down
        .send(Frame::Command(write("cmd_2", "/var/lib/ever-one/notes")))
        .await
        .unwrap();
    assert!(matches!(
        result_of(one.next_real().await).1,
        Outcome::Ok { .. }
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the control ran");
    let audit = std::fs::read_to_string(dir.join("audit.log")).unwrap();
    let refused = audit
        .lines()
        .find(|l| l.contains("cmd_1"))
        .unwrap_or_default();
    assert!(
        refused.contains("\"refused\"") && refused.contains("/etc/shadow"),
        "{audit}"
    );
    cancel.cancel();
    let _ = task.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn commands_are_refused_without_running_when_unknown_expired_or_malformed() {
    let (runtime, runs) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let code = |outcome: Outcome| match outcome {
        Outcome::Error { code, .. } => code.0,
        other => panic!("a refusal, not {other:?}"),
    };

    one.command("cmd_1", "k1", "teleport.now", None).await;
    assert_eq!(
        code(result_of(one.next_real().await).1),
        ErrorCode::UNSUPPORTED
    );

    // Expired by One's clock (`welcome.now_ms` was 0, so the agent's own clock is used).
    one.command("cmd_2", "k2", "echo", Some(1)).await;
    assert_eq!(code(result_of(one.next_real().await).1), ErrorCode::EXPIRED);

    one.command("cmd_3", "has a space", "echo", None).await;
    assert_eq!(code(result_of(one.next_real().await).1), ErrorCode::INVALID);
    one.command("cmd_4", "k4", "Echo; reboot", None).await;
    assert_eq!(code(result_of(one.next_real().await).1), ErrorCode::INVALID);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "none of them ran");

    // A handler that crashes is a failed command, and the key may be tried again.
    one.command("cmd_5", "k5", "crash", None).await;
    assert_eq!(code(result_of(one.next_real().await).1), ErrorCode::FAILED);
    one.command("cmd_6", "k5", "crash", None).await;
    let (_, outcome, replayed) = result_of(one.next_real().await);
    assert_eq!(
        (code(outcome).as_str(), replayed),
        (ErrorCode::FAILED, false)
    );

    // Known-good control: an unexpired, well-formed, known command runs.
    one.command("cmd_7", "k7", "echo", Some(u64::MAX)).await;
    assert!(matches!(
        result_of(one.next_real().await).1,
        Outcome::Ok { .. }
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    cancel.cancel();
    let _ = task.await;
}

#[tokio::test(start_paused = true)]
async fn an_idle_link_sends_a_frame_at_least_every_5_s() {
    let (runtime, _) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    // One keeps its side alive (a ping every 5 s) and watches the agent's side for a minute.
    let started = Instant::now();
    let mut last = started;
    let mut frames = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(PING_EVERY_MS));
    while started.elapsed() < Duration::from_secs(60) {
        tokio::select! {
            _ = tick.tick() => {
                one.down.send(Frame::Ping(Ping::default())).await.unwrap();
            }
            got = one.next() => {
                let (at, frame) = got;
                assert!(matches!(frame, Frame::Ping(_)), "an idle link sends pings: {frame:?}");
                let gap = at - last;
                assert!(gap <= Duration::from_millis(PING_EVERY_MS), "a gap of {gap:?}");
                last = at;
                frames += 1;
            }
        }
    }
    assert!(frames >= 11, "{frames} frames in a minute");
    assert!(!task.is_finished(), "a link whose both sides ping stays up");
    cancel.cancel();
    assert_eq!(task.await.unwrap(), End::Cancelled);
}

#[tokio::test(start_paused = true)]
async fn a_silent_peer_is_noticed_within_15_s() {
    let (runtime, _) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let _ = one.next().await;
    // One says nothing more (its end stays open: a dead peer, not a closed socket).
    let silent_since = Instant::now();
    let end = task.await.unwrap();
    assert_eq!(end, End::Lost("One has been silent".into()));
    let noticed = silent_since.elapsed();
    assert!(
        noticed <= Duration::from_millis(SILENT_AFTER_MS + PING_EVERY_MS)
            && noticed >= Duration::from_millis(SILENT_AFTER_MS - PING_EVERY_MS),
        "noticed after {noticed:?}"
    );
    drop(one);
}

#[tokio::test(start_paused = true)]
async fn a_link_that_stops_taking_frames_drops_old_logs_and_still_runs_commands() {
    // A small bulk lane, so the test overflows it quickly.
    let (runtime, runs) = runtime(Outbox::with_capacity(64, 4));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;

    // The peer stops reading: the writer's next send does not finish.
    one.gate.send(false).unwrap();
    let line = |n: usize| LogLine {
        at_ms: 1,
        source: "c1".into(),
        stream: Stream::Stdout,
        text: format!("line {n}"),
        workload: None,
    };
    for n in 0..50 {
        runtime.outbox().logs(vec![line(n)]);
        runtime
            .outbox()
            .metrics(vec![ever_one_node_proto::frame::Sample {
                at_ms: 1,
                name: "cpu_millis".into(),
                subject: String::new(),
                value: 1.0,
                labels: std::collections::BTreeMap::new(),
                minute: None,
            }]);
    }
    // Commands still arrive and run while nothing can be sent.
    for n in 0..5 {
        one.command(&format!("cmd_{n}"), &format!("k{n}"), "echo", None)
            .await;
    }
    for _ in 0..100 {
        if runs.load(Ordering::SeqCst) == 5 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        runs.load(Ordering::SeqCst),
        5,
        "commands ran while the link was stalled"
    );
    let drops = runtime.outbox().drops();
    assert!(drops.logs > 0 && drops.metrics > 0, "{drops:?}");
    assert!(runtime.outbox().bulk_len() <= 4, "the lane stayed bounded");

    // The peer reads again: every result arrives, and a batch says how many were dropped.
    one.gate.send(true).unwrap();
    let mut results = 0;
    let mut reported_drops = 0;
    let mut kinds = std::collections::BTreeSet::new();
    while results < 5 || reported_drops == 0 {
        let (_, frame) = one.next().await;
        kinds.insert(frame.kind().to_owned());
        match frame {
            Frame::Result(result) => {
                assert!(matches!(result.outcome, Outcome::Ok { .. }));
                results += 1;
            }
            Frame::Logs(batch) => reported_drops += batch.dropped,
            Frame::Metrics(batch) => reported_drops += batch.dropped,
            _ => {}
        }
    }
    assert_eq!(results, 5);
    // No frame on the wire is a `pty` frame (the type does not exist), and every frame is one
    // this protocol names.
    assert!(!kinds.contains("pty"));
    assert!(
        kinds.iter().all(|k| Frame::KINDS.contains(&k.as_str())),
        "{kinds:?}"
    );
    cancel.cancel();
    let _ = task.await;
}

/// An `inventory.changed` queued once is queued again once the writer sent it, and once it was lost
/// with a writer the session cut off in the middle of a send; never waits behind one that will not
/// be sent.
#[tokio::test(start_paused = true)]
async fn a_change_is_queued_again_once_sent_or_lost_with_a_cut_off_writer() {
    let (runtime, _) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let changed = || ever_one_node_proto::frame::Event {
        kind: ever_one_discovery_api::CHANGED_EVENT.into(),
        at_ms: 1,
        task: None,
        data: Value::Null,
    };
    // Sent: the next one is queued and sent too.
    for n in 0..2 {
        assert!(runtime.outbox().event_once(changed()));
        let frame = tokio::time::timeout(Duration::from_secs(5), one.next_real()).await;
        assert!(
            matches!(&frame, Ok(Frame::Event(event)) if event.kind == changed().kind),
            "change {n} sent: {frame:?}"
        );
    }
    // The peer stops reading: the writer takes the change and its send does not finish.
    one.gate.send(false).unwrap();
    assert!(runtime.outbox().event_once(changed()));
    tokio::time::sleep(Duration::from_millis(10)).await;
    // The agent stops: the session waits for the writer, then cuts it off.
    cancel.cancel();
    let _ = task.await;
    assert!(runtime.outbox().event_once(changed()));
    let queued = runtime.outbox().control_rx.lock().await.try_recv();
    assert!(
        matches!(&queued, Ok(Frame::Event(event)) if event.kind == changed().kind),
        "queued again: {queued:?}"
    );
}

/// A change said while the writer's send of the last one hangs waits in the lane, and is still
/// there once the session cut that writer off. Freed only once sent, it would be taken as waiting,
/// say nothing, and be lost with the writer.
#[tokio::test(start_paused = true)]
async fn a_change_said_while_a_send_hangs_waits_past_a_cut_off_writer() {
    let (runtime, _) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let changed = || ever_one_node_proto::frame::Event {
        kind: ever_one_discovery_api::CHANGED_EVENT.into(),
        at_ms: 1,
        task: None,
        data: Value::Null,
    };
    // The peer stops reading: the writer takes the first change and its send does not finish.
    one.gate.send(false).unwrap();
    assert!(runtime.outbox().event_once(changed()));
    tokio::time::sleep(Duration::from_millis(10)).await;
    // A container is deployed meanwhile: its change waits, once.
    for _ in 0..3 {
        assert!(runtime.outbox().event_once(changed()));
    }
    // The agent stops: the session waits for the writer, then cuts it off.
    cancel.cancel();
    let _ = task.await;
    let waiting: Vec<Frame> = {
        let mut rx = runtime.outbox().control_rx.lock().await;
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    };
    assert!(
        matches!(&waiting[..], [Frame::Event(event)] if event.kind == changed().kind),
        "the deploy's change still waits, once: {waiting:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_key_that_is_still_running_is_answered_accepted_and_too_many_are_busy() {
    let release = Arc::new(tokio::sync::Notify::new());
    let held = release.clone();
    let handlers = Handlers::new().with(
        "slow",
        Arc::new(HandlerFn(move |_: Command| {
            let held = held.clone();
            async move {
                held.notified().await;
                Outcome::Ok { value: Value::Null }
            }
        })),
    );
    let runtime = Runtime::new(handlers, Arc::new(Outbox::new()));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;

    one.command("cmd_1", "k1", "slow", None).await;
    one.command("cmd_2", "k1", "slow", None).await;
    let (id, outcome, _) = result_of(one.next_real().await);
    assert_eq!(id, "cmd_2");
    let Outcome::Accepted { task: status } = outcome else {
        panic!("accepted");
    };
    assert_eq!(
        (status.key.as_str(), status.state),
        ("k1", TaskState::InProgress)
    );

    // Fill the remaining slots; one more is refused as busy and may be sent again.
    for n in 2..=super::runtime::MAX_IN_FLIGHT {
        one.command(&format!("cmd_s{n}"), &format!("s{n}"), "slow", None)
            .await;
    }
    one.command("cmd_over", "over", "slow", None).await;
    let (id, outcome, _) = result_of(one.next_real().await);
    assert_eq!(id, "cmd_over");
    let Outcome::Error { code, .. } = outcome else {
        panic!("busy");
    };
    assert!(code.retryable());

    release.notify_waiters();
    let (_, outcome, _) = result_of(one.next_real().await);
    assert!(matches!(outcome, Outcome::Ok { .. }));
    cancel.cancel();
    let _ = task.await;
}

#[tokio::test(start_paused = true)]
async fn one_can_close_the_link_and_a_frame_that_does_not_travel_down_ends_it() {
    let (runtime, _) = runtime(Outbox::new());
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let bye = Bye::new(Bye::REPLACED, "another agent holds this server");
    one.down.send(Frame::Bye(bye.clone())).await.unwrap();
    assert_eq!(task.await.unwrap(), End::Closed(bye));

    // A refusal instead of `welcome` is a close too.
    let (task, mut one) = start(&runtime, &cancel);
    let _ = one.next().await;
    let refusal = Bye::new(Bye::REVOKED, "");
    one.down.send(Frame::Bye(refusal.clone())).await.unwrap();
    assert_eq!(task.await.unwrap(), End::Closed(refusal));

    // The agent takes commands from One; it never takes a result, an event or a batch.
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    one.down
        .send(Frame::Logs(ever_one_node_proto::frame::LogBatch::default()))
        .await
        .unwrap();
    assert!(matches!(task.await.unwrap(), End::Protocol(_)));
}

#[test]
fn reconnect_waits_double_from_1_s_to_60_s_with_jitter() {
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    let ceilings = [1u64, 2, 4, 8, 16, 32, 60, 60, 60];
    for ceiling in ceilings {
        // The lowest and the highest draw of each step.
        let mut low = Backoff {
            step: backoff.step,
            ..Backoff::new(backoff.min, backoff.max)
        };
        let floor = low.next(0);
        let top = backoff.next(ceiling * 500);
        assert_eq!(
            floor,
            Duration::from_millis(ceiling * 500),
            "step to {ceiling} s"
        );
        assert_eq!(top, Duration::from_secs(ceiling));
    }
    backoff.reset();
    assert!(backoff.next(12_345) <= Duration::from_secs(1));
    // Two agents with different draws do not wait the same time.
    let mut a = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    let mut b = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    a.step = 5;
    b.step = 5;
    assert_ne!(a.next(1_000), b.next(9_000));
}

/// Spec 080 decision 23: a runtime with nothing pinned (no identity, or an identity that has not
/// enrolled for a certificate) runs a command and tells its handler that nobody this node can
/// check signed it.
#[tokio::test(start_paused = true)]
async fn a_handler_is_told_nothing_was_verified_while_nothing_is_pinned() {
    for identity in [None, Some(crate::identity::Identity::load(None))] {
        let (runtime, _) = runtime(Outbox::new());
        if let Some(identity) = identity {
            runtime.set_identity(identity);
        }
        let cancel = CancellationToken::new();
        let (task, mut one) = start(&runtime, &cancel);
        one.welcome().await;
        one.command("cmd_1", "k1", "signer", None).await;
        let Outcome::Ok { value } = result_of(one.next_real().await).1 else {
            panic!("the signer's answer");
        };
        assert_eq!(value, json!({ "signed": null }));
        cancel.cancel();
        let _ = task.await;
    }
}

/// A-H04-8 on the session: an agent that pinned One's command key runs only the commands One signed
/// for this node, and its audit file has a line for each one, refusals too.
#[tokio::test(start_paused = true)]
#[allow(
    clippy::too_many_lines,
    reason = "one session: each command signed or not, then the audit lines of all"
)]
async fn an_enrolled_agent_runs_only_commands_one_signed_and_audits_each() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    let rng = ring::rand::SystemRandom::new();
    let pair = || {
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap()
    };
    let (real, forged) = (pair(), pair());
    let identity = crate::identity::Identity::load(None);
    identity
        .accept(&json!({
            "certificate": "-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n",
            "server": "srv_test",
            "command_key": STANDARD.encode(real.public_key().as_ref()),
            "renew_at": u64::MAX,
        }))
        .unwrap();
    let dir = std::env::temp_dir().join(format!("ever-one-link-audit-{}", ulid::Ulid::new()));
    let (runtime, runs) = runtime(Outbox::new());
    runtime.set_identity(identity);
    runtime.set_audit(Arc::new(crate::audit::Audit::at(Some(&dir))));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;

    let command = |id: &str, by: Option<&Ed25519KeyPair>| {
        let mut c = Command {
            id: id.into(),
            key: format!("key-{id}"),
            name: "echo".into(),
            payload: json!({}),
            expires_at_ms: None,
            principal: Some("acc_1".into()),
            plan: None,
            sig: None,
        };
        c.sig = by.map(|k| {
            STANDARD.encode(
                k.sign(&ever_one_node_proto::identity::command_message(
                    "srv_test", &c,
                ))
                .as_ref(),
            )
        });
        c
    };
    let code = |outcome: Outcome| match outcome {
        Outcome::Error { code, .. } => code.0,
        other => panic!("a refusal, not {other:?}"),
    };
    for refused in [command("cmd_1", None), command("cmd_2", Some(&forged))] {
        one.down.send(Frame::Command(refused)).await.unwrap();
        assert_eq!(
            code(result_of(one.next_real().await).1),
            ErrorCode::FORBIDDEN
        );
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "neither ran");
    // Known-good control: One's own signature runs it.
    one.down
        .send(Frame::Command(command("cmd_3", Some(&real))))
        .await
        .unwrap();
    assert!(matches!(
        result_of(one.next_real().await).1,
        Outcome::Ok { .. }
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // Spec 080 decision 23: a handler reads what the command was verified under, the pinned key
    // and this node, and never checks a signature itself.
    let mut asked = command("cmd_4", None);
    asked.name = "signer".into();
    asked.sig = Some(
        STANDARD.encode(
            real.sign(&ever_one_node_proto::identity::command_message(
                "srv_test", &asked,
            ))
            .as_ref(),
        ),
    );
    one.down.send(Frame::Command(asked)).await.unwrap();
    let Outcome::Ok { value } = result_of(one.next_real().await).1 else {
        panic!("the signer's answer");
    };
    assert_eq!(
        value["signed"],
        crate::identity::signer_id(real.public_key().as_ref(), "srv_test")
    );

    let text = std::fs::read_to_string(dir.join("audit.log")).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let phases: Vec<(&str, &str)> = lines
        .iter()
        .map(|l| (l["id"].as_str().unwrap(), l["phase"].as_str().unwrap()))
        .collect();
    assert_eq!(
        phases,
        vec![
            ("cmd_1", "refused"),
            ("cmd_2", "refused"),
            ("cmd_3", "before"),
            ("cmd_3", "after"),
            ("cmd_4", "before"),
            ("cmd_4", "after"),
        ]
    );
    assert!(lines.iter().all(|l| l["principal"] == "acc_1"));
    cancel.cancel();
    let _ = task.await;
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A task handler that waits for the test to let it finish, keeps a leftover and reports progress.
struct Gated {
    runs: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl super::CommandHandler for Gated {
    async fn handle(&self, _command: &Command) -> Outcome {
        unreachable!("a task runs through run_task")
    }

    fn is_task(&self) -> bool {
        true
    }

    async fn run_task(&self, command: &Command, task: &super::TaskContext) -> Outcome {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if let Some(dir) = task.scratch() {
            std::fs::write(dir.join("partial"), b"half").unwrap();
        }
        task.progress(json!({ "step": "pulling" }));
        self.release.notified().await;
        if command.payload["fail"] == true {
            return Outcome::failed(
                "pull",
                ever_one_node_proto::command::Failure::new("pull", "check the registry")
                    .with_output("denied: no such image"),
            );
        }
        Outcome::Ok {
            value: json!({ "pulled": task.key() }),
        }
    }
}

fn tasked(tasks: Arc<super::Tasks>) -> (Arc<Runtime>, Arc<AtomicUsize>, Arc<tokio::sync::Notify>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let handlers = Handlers::new().with(
        "image.pull",
        Arc::new(Gated {
            runs: runs.clone(),
            release: release.clone(),
        }),
    );
    let runtime = Runtime::new(handlers, Arc::new(Outbox::new()));
    runtime.set_tasks(tasks);
    (runtime, runs, release)
}

impl One {
    async fn send(&self, id: &str, key: &str, name: &str, payload: Value) {
        self.down
            .send(Frame::Command(Command {
                id: id.into(),
                key: key.into(),
                name: name.into(),
                payload,
                expires_at_ms: None,
                principal: Some("acc_1".into()),
                plan: None,
                sig: None,
            }))
            .await
            .unwrap();
    }

    /// The next frame that is neither a ping nor an event.
    async fn next_result(&mut self) -> Frame {
        loop {
            match self.next_real().await {
                Frame::Event(event) => self.events.push(event),
                frame => return frame,
            }
        }
    }

    /// The next event of `kind`.
    async fn next_event(&mut self, kind: &str) -> ever_one_node_proto::frame::Event {
        if let Some(at) = self.events.iter().position(|e| e.kind == kind) {
            return self.events.remove(at);
        }
        loop {
            if let Frame::Event(event) = self.next_real().await
                && event.kind == kind
            {
                return event;
            }
        }
    }
}

/// Decision 13a: a task is answered `accepted` at once, the same key again answers its state
/// and never runs it twice, `task.status` reads it, `task.clean` refuses while it runs and then
/// removes its record.
#[tokio::test(start_paused = true)]
async fn a_task_is_accepted_runs_once_and_answers_its_state() {
    use ever_one_node_proto::frame::Event;
    let (runtime, runs, release) = tasked(Arc::new(super::Tasks::in_memory()));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;

    one.send("cmd_1", "pull-1", "image.pull", json!({})).await;
    let (_, outcome, replayed) = result_of(one.next_result().await);
    let Outcome::Accepted { task: status } = outcome else {
        panic!("accepted, not {outcome:?}");
    };
    assert_eq!(
        (status.state, status.key.as_str(), replayed),
        (TaskState::InProgress, "pull-1", false)
    );
    let progress = one.next_event(Event::TASK_PROGRESS).await;
    assert_eq!(progress.task.as_deref(), Some("pull-1"));
    // The same key while it runs: its state, not a second run.
    one.send("cmd_2", "pull-1", "image.pull", json!({})).await;
    let (_, outcome, _) = result_of(one.next_result().await);
    assert!(
        matches!(&outcome, Outcome::Accepted { task } if task.progress["step"] == "pulling"),
        "{outcome:?}"
    );
    one.send("cmd_3", "st-1", "task.status", json!({ "key": "pull-1" }))
        .await;
    let (_, outcome, _) = result_of(one.next_result().await);
    assert!(
        matches!(&outcome, Outcome::Ok { value } if value["state"] == "in_progress"),
        "{outcome:?}"
    );
    one.send("cmd_4", "cl-1", "task.clean", json!({ "key": "pull-1" }))
        .await;
    let (_, outcome, _) = result_of(one.next_result().await);
    assert!(
        matches!(&outcome, Outcome::Error { code, .. } if code.as_str() == ErrorCode::CONFLICT),
        "{outcome:?}"
    );

    // It ends: One hears it, and the same key answers the result, replayed.
    release.notify_one();
    let ended = one.next_event(Event::TASK_ENDED).await;
    assert_eq!(ended.data["state"], "succeeded");
    one.send("cmd_5", "pull-1", "image.pull", json!({})).await;
    let (_, outcome, replayed) = result_of(one.next_result().await);
    assert_eq!(
        (outcome, replayed),
        (
            Outcome::Ok {
                value: json!({ "pulled": "pull-1" })
            },
            true
        )
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1, "one key, one run");

    // A failed task keeps its failure, with what to do next.
    one.send("cmd_6", "pull-2", "image.pull", json!({ "fail": true }))
        .await;
    let _ = one.next_result().await;
    release.notify_one();
    let _ = one.next_event(Event::TASK_ENDED).await;
    one.send("cmd_7", "pull-2", "image.pull", json!({ "fail": true }))
        .await;
    let (_, outcome, _) = result_of(one.next_result().await);
    let Outcome::Error { code, failure, .. } = outcome else {
        panic!("failed");
    };
    let failure = failure.expect("a structured failure");
    assert_eq!(code.as_str(), ErrorCode::FAILED);
    assert_eq!(
        (failure.phase.as_str(), failure.output_tail.as_str()),
        ("pull", "denied: no such image")
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // `task.clean` removes a finished task; its key then starts anew (known-good control).
    one.send("cmd_8", "cl-2", "task.clean", json!({ "key": "pull-2" }))
        .await;
    let (_, outcome, _) = result_of(one.next_result().await);
    assert!(
        matches!(&outcome, Outcome::Ok { value } if value["cleaned"] == true),
        "{outcome:?}"
    );
    one.send("cmd_9", "pull-2", "image.pull", json!({})).await;
    let (_, outcome, _) = result_of(one.next_result().await);
    assert!(matches!(outcome, Outcome::Accepted { .. }), "{outcome:?}");
    release.notify_one();
    let _ = one.next_event(Event::TASK_ENDED).await;
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    // A `task.*` command without a key is refused.
    one.send("cmd_10", "st-2", "task.status", json!({})).await;
    let (_, outcome, _) = result_of(one.next_result().await);
    assert!(
        matches!(&outcome, Outcome::Error { code, .. } if code.as_str() == ErrorCode::INVALID),
        "{outcome:?}"
    );
    cancel.cancel();
    let _ = task.await;
}

/// A-H04-17: a task sent again with the same key after an agent restart reports its journalled
/// state and does not run twice; one the restart cut short is failed with the next step, and
/// `task.clean` removes its leftovers.
#[tokio::test(start_paused = true)]
async fn after_a_restart_a_task_answers_from_its_journal_and_never_runs_twice() {
    use ever_one_node_proto::frame::Event;
    let dir = std::env::temp_dir().join(format!("ever-one-link-tasks-{}", ulid::Ulid::new()));
    let leftover = {
        let tasks = Arc::new(super::Tasks::load(Some(&dir)));
        let (runtime, _, release) = tasked(tasks.clone());
        let cancel = CancellationToken::new();
        let (task, mut one) = start(&runtime, &cancel);
        one.welcome().await;
        one.send("cmd_1", "done-1", "image.pull", json!({})).await;
        let _ = one.next_result().await;
        release.notify_one();
        let _ = one.next_event(Event::TASK_ENDED).await;
        // A second task still runs when the agent stops.
        one.send("cmd_2", "cut-1", "image.pull", json!({})).await;
        let _ = one.next_result().await;
        let _ = one.next_event(Event::TASK_PROGRESS).await;
        cancel.cancel();
        let _ = task.await;
        tasks.scratch("cut-1").unwrap().join("partial")
    };
    assert!(leftover.exists());

    let (runtime, runs, _) = tasked(Arc::new(super::Tasks::load(Some(&dir))));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    one.send("cmd_3", "done-1", "image.pull", json!({})).await;
    let (_, outcome, replayed) = result_of(one.next_result().await);
    assert_eq!(
        (outcome, replayed),
        (
            Outcome::Ok {
                value: json!({ "pulled": "done-1" })
            },
            true
        )
    );
    one.send("cmd_4", "cut-1", "image.pull", json!({})).await;
    let (_, outcome, _) = result_of(one.next_result().await);
    let Outcome::Error { failure, .. } = outcome else {
        panic!("the task the restart cut short is failed");
    };
    assert!(failure.unwrap().next_step.contains("task.clean"));
    assert_eq!(runs.load(Ordering::SeqCst), 0, "nothing ran again");
    one.send("cmd_5", "cl-1", "task.clean", json!({ "key": "cut-1" }))
        .await;
    let _ = one.next_result().await;
    assert!(!leftover.exists(), "task.clean removed the leftovers");
    cancel.cancel();
    let _ = task.await;
    std::fs::remove_dir_all(&dir).unwrap();
}
#[tokio::test(start_paused = true)]
async fn a_handler_sees_its_commands_deadline_and_none_without_one() {
    let handlers = Handlers::new().with(
        "when",
        Arc::new(HandlerFn(|_: Command| async {
            let left = super::deadline().map(|at| {
                at.saturating_duration_since(std::time::Instant::now())
                    .as_secs()
            });
            Outcome::Ok {
                value: json!({ "left_s": left }),
            }
        })),
    );
    let runtime = Runtime::new(handlers, Arc::new(Outbox::new()));
    let cancel = CancellationToken::new();
    let (task, mut one) = start(&runtime, &cancel);
    one.welcome().await;
    let now_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    one.command("cmd_1", "k1", "when", Some(now_ms + 60_000))
        .await;
    let (_, outcome, _) = result_of(one.next_real().await);
    let Outcome::Ok { value } = outcome else {
        panic!("ok");
    };
    let left = value["left_s"].as_u64().unwrap();
    assert!((50..=60).contains(&left), "{left}");
    // Known-good control: without an expiry there is no deadline.
    one.command("cmd_2", "k2", "when", None).await;
    let (_, outcome, _) = result_of(one.next_real().await);
    assert_eq!(
        outcome,
        Outcome::Ok {
            value: json!({ "left_s": null })
        }
    );
    // And none outside a command.
    assert!(super::deadline().is_none());
    cancel.cancel();
    let _ = task.await;
}
