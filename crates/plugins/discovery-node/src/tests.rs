//! The `node` source against a stand-in target directory and agent channel: the tenancy check,
//! the listing, the paging, acting in place, and the mapping of the agent's refusals.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload_target::{
    AgentCallError, AgentChannel, AgentLink, AgentRole, CallContext, IdempotencyKey, ListedTarget,
    SingleUseToken, TargetDirectory, TargetDraft, TargetError, TargetKind, TargetRegistrar,
    TargetRow,
};
use ever_one_discovery_api::inventory::Item;
use ever_one_discovery_api::page::{self, ScanPage};
use ever_one_discovery_api::{
    Action, Alias, AliasMap, DiscoverySource, InPlaceOffer, Inventory, SCAN_COMMAND, ScanRequest,
    SourceError, Verb,
};
use serde_json::{Value, json};

use super::{
    CONTROL_OFF, LINKED_EVENT, MAX_PAGES, NO_CERTIFICATE, NO_STATE_DIR, NOT_SAID, NodeSource,
    READ_OFF, act_refusal,
};

/// How the stand-in agent answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Pages of the inventory, `bytes` of items each.
    Pages { bytes: usize },
    /// Every page says another follows.
    Endless,
    /// The link is down.
    Unreachable,
    /// The agent does not know the command.
    Unsupported,
    /// No answer in time.
    TimedOut,
    /// Not a scan page.
    Garbage,
}

/// One command sent with [`AgentChannel::call_for`].
#[derive(Debug, Clone, PartialEq)]
struct Sent {
    command: String,
    payload: Value,
    principal: Option<String>,
    plan: Option<String>,
}

struct Agent {
    inventory: Inventory,
    mode: Mode,
    connected: bool,
    calls: Mutex<Vec<(String, Value, String)>>,
    /// What `call_for` sent, in order.
    sent: Mutex<Vec<Sent>>,
    /// The idempotency key of each `call_for`, in order.
    keys: Mutex<Vec<String>>,
    /// The agent's refusal of every `adopted.<verb>` (`None`: it answers `{ "state": "running" }`).
    refuse: Mutex<Option<AgentCallError>>,
    /// The agent's refusal of every alias map (`None`: it takes it).
    refuse_aliases: Mutex<Option<AgentCallError>>,
    /// What the host's owner allows (`ONE_AGENT_ADOPTED`): the `adopted.*` commands the agent
    /// advertises.
    adopted: Mutex<&'static str>,
    /// The agent's answer to an alias map it takes (`None`: it takes every entry, and says what
    /// it allows and offers).
    aliases_answer: Mutex<Option<Value>>,
}

#[async_trait]
impl AgentChannel for Agent {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn call(
        &self,
        command: &str,
        payload: Value,
        key: IdempotencyKey,
    ) -> Result<Value, TargetError> {
        self.calls.lock().unwrap().push((
            command.to_owned(),
            payload.clone(),
            key.as_str().to_owned(),
        ));
        let request: ScanRequest = serde_json::from_value(payload).unwrap();
        let offset = request.page.as_ref().map_or(0, |p| p.offset);
        match self.mode {
            Mode::Pages { bytes } => {
                let one = page::page("scan-7", &self.inventory, offset, bytes);
                Ok(serde_json::to_value(one).unwrap())
            }
            Mode::Endless => {
                let mut one: ScanPage = page::page("scan-7", &self.inventory, 0, 1);
                one.offset = offset;
                one.next = Some(offset + 1);
                Ok(serde_json::to_value(one).unwrap())
            }
            Mode::Unreachable => Err(TargetError::Unreachable("node srv_1".into())),
            Mode::Unsupported => Err(TargetError::Unsupported(command.to_owned())),
            Mode::TimedOut => Err(TargetError::Transient("no answer in time".into())),
            Mode::Garbage => Ok(serde_json::json!({ "hello": "world" })),
        }
    }

    async fn call_for(
        &self,
        command: &str,
        payload: Value,
        key: IdempotencyKey,
        cx: &CallContext,
    ) -> Result<Value, AgentCallError> {
        self.keys.lock().unwrap().push(key.as_str().to_owned());
        self.sent.lock().unwrap().push(Sent {
            command: command.to_owned(),
            payload,
            principal: cx.principal.clone(),
            plan: cx.plan.clone(),
        });
        let advertised = match *self.adopted.lock().unwrap() {
            "off" => false,
            "read" => matches!(
                command,
                "adopted.aliases" | "adopted.status" | "adopted.logs"
            ),
            _ => true,
        };
        if !advertised {
            return Err(AgentCallError::Target(TargetError::Unsupported(
                command.to_owned(),
            )));
        }
        if command == "adopted.aliases" {
            return match self.refuse_aliases.lock().unwrap().clone() {
                Some(e) => Err(e),
                None => Ok(self
                    .aliases_answer
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| {
                        json!({
                            "aliases": 1,
                            "refused": [],
                            "allows": *self.adopted.lock().unwrap(),
                            "verbs": {},
                        })
                    })),
            };
        }
        match self.refuse.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(json!({ "state": "running" })),
        }
    }
}

struct Directory {
    rows: Vec<TargetRow>,
    agent: Option<Arc<Agent>>,
}

#[async_trait]
impl TargetRegistrar for Directory {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        Err(OneError::internal("not in this test"))
    }

    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        Ok(())
    }

    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        Err(OneError::internal("not in this test"))
    }

    async fn link(&self, target: &str) -> Result<Option<AgentLink>, OneError> {
        Ok(self
            .rows
            .iter()
            .any(|r| r.id == target)
            .then(|| self.agent.clone().map(|a| a as AgentLink))
            .flatten())
    }

    async fn resolve(&self, target: &str) -> Result<Option<TargetRow>, OneError> {
        Ok(self.rows.iter().find(|r| r.id == target).cloned())
    }

    async fn list(
        &self,
        workspace: WorkspaceId,
        kind: Option<TargetKind>,
    ) -> Result<Vec<ListedTarget>, OneError> {
        let linked = self.agent.as_ref().is_some_and(|a| a.connected);
        Ok(self
            .rows
            .iter()
            .filter(|r| r.workspace == Some(workspace) && kind.is_none_or(|k| r.kind == k))
            .map(|r| ListedTarget {
                row: r.clone(),
                linked,
            })
            .collect())
    }
}

fn inventory(items: usize) -> Inventory {
    Inventory::assemble(
        5,
        6,
        vec![],
        (0..items)
            .map(|n| {
                Item::new("unit", &format!("u{n:03}.service"), "u").attr("pad", "x".repeat(200))
            })
            .collect(),
    )
}

struct Setup {
    source: NodeSource,
    agent: Arc<Agent>,
    ws: WorkspaceId,
}

fn setup(mode: Mode, connected: bool) -> Setup {
    setup_with(mode, connected, inventory(40))
}

/// [`setup`], with the agent's scan finding `found`.
fn setup_with(mode: Mode, connected: bool, found: Inventory) -> Setup {
    let ws = WorkspaceId::new();
    let mut node = TargetRow::new("tgt_node", TargetKind::Node, "box");
    node.workspace = Some(ws);
    node.capabilities.regions = vec!["fsn1".into()];
    let mut cluster = TargetRow::new("tgt_cluster", TargetKind::Kubernetes, "k");
    cluster.workspace = Some(ws);
    let platform = TargetRow::new("tgt_platform", TargetKind::Node, "shared");
    let agent = Arc::new(Agent {
        inventory: found,
        mode,
        connected,
        calls: Mutex::new(Vec::new()),
        sent: Mutex::new(Vec::new()),
        keys: Mutex::new(Vec::new()),
        refuse: Mutex::new(None),
        refuse_aliases: Mutex::new(None),
        adopted: Mutex::new("control"),
        aliases_answer: Mutex::new(None),
    });
    let directory = TargetDirectory::new();
    directory
        .install(Arc::new(Directory {
            rows: vec![node, cluster, platform],
            agent: Some(agent.clone()),
        }))
        .unwrap();
    Setup {
        source: NodeSource::new(directory),
        agent,
        ws,
    }
}

#[tokio::test]
async fn a_scan_follows_the_pages_and_joins_them_into_the_whole_inventory() {
    let s = setup(Mode::Pages { bytes: 1_500 }, true);
    let got = s
        .source
        .scan(s.ws, "tgt_node", &ScanRequest::default())
        .await
        .unwrap();
    // The whole inventory: every page, once, in order; and an agent that does not say what it
    // carries out in place offers nothing.
    let mut expected = s.agent.inventory.clone();
    expected.in_place = Some(InPlaceOffer::default());
    assert_eq!(got, expected, "every page, once, in order");
    let calls = s.agent.calls.lock().unwrap().clone();
    assert!(calls.len() > 3, "a small page size makes several pages");
    assert!(calls.iter().all(|(c, _, _)| c == SCAN_COMMAND));
    // The first asks for a new scan; every later one for a page of that scan.
    assert!(calls[0].1.get("page").is_none());
    assert_eq!(calls[1].1["page"]["scan"], "scan-7");
    // Each page is its own command: no two share an idempotency key.
    let mut keys: Vec<&String> = calls.iter().map(|(_, _, k)| k).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), calls.len());
    // The joined answer is a valid inventory.
    assert!(got.validate().is_ok());
}

#[tokio::test]
async fn only_a_node_target_of_the_asking_workspace_is_a_place() {
    let s = setup(Mode::Pages { bytes: 1_000_000 }, true);
    // Control: the workspace's own server scans.
    assert!(
        s.source
            .scan(s.ws, "tgt_node", &ScanRequest::default())
            .await
            .is_ok()
    );
    let before = s.agent.calls.lock().unwrap().len();
    for (ws, id) in [
        (WorkspaceId::new(), "tgt_node"),
        (s.ws, "tgt_cluster"),
        (s.ws, "tgt_platform"),
        (s.ws, "tgt_missing"),
    ] {
        assert_eq!(
            s.source.scan(ws, id, &ScanRequest::default()).await,
            Err(SourceError::NotFound),
            "{id}"
        );
    }
    assert_eq!(
        s.agent.calls.lock().unwrap().len(),
        before,
        "nothing is sent for a place that is not the workspace's"
    );
}

#[tokio::test]
async fn the_agents_refusals_become_the_sources() {
    let cases = [
        (Mode::Unreachable, true, "offline"),
        (Mode::Pages { bytes: 1_000 }, false, "offline"),
        (Mode::TimedOut, true, "offline"),
        (Mode::Unsupported, true, "unsupported"),
        (Mode::Garbage, true, "invalid"),
        (Mode::Endless, true, "invalid"),
    ];
    for (mode, connected, want) in cases {
        let s = setup(mode, connected);
        let got = s
            .source
            .scan(s.ws, "tgt_node", &ScanRequest::default())
            .await
            .unwrap_err();
        let is = match &got {
            SourceError::Offline(_) => "offline",
            SourceError::Unsupported(_) => "unsupported",
            SourceError::Invalid(_) => "invalid",
            _ => "other",
        };
        assert_eq!(is, want, "{mode:?}: {got}");
        if mode == Mode::Unsupported {
            assert_eq!(
                got,
                SourceError::Unsupported("this server's agent is too old to scan".into())
            );
        }
        if mode == Mode::Endless {
            assert_eq!(
                s.agent.calls.lock().unwrap().len(),
                MAX_PAGES,
                "the paging stops"
            );
        }
        if !connected {
            assert!(
                s.agent.calls.lock().unwrap().is_empty(),
                "nothing sent to a down link"
            );
        }
    }
}

#[tokio::test]
async fn a_workspace_lists_its_own_servers_with_whether_their_agent_is_linked() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let listed = s.source.list(s.ws).await.unwrap();
    assert_eq!(listed.len(), 1, "the node target only: {listed:?}");
    let place = &listed[0];
    assert_eq!(
        (
            place.kind.as_str(),
            place.id.as_str(),
            place.name.as_str(),
            place.online
        ),
        ("node", "tgt_node", "box", true)
    );
    assert_eq!(place.detail, "fsn1", "its region when it has no address");
    // Control: another workspace sees none of it, and a down link is listed offline.
    assert_eq!(
        s.source.list(WorkspaceId::new()).await.unwrap(),
        Vec::<ever_one_discovery_api::SourceRef>::new()
    );
    let down = setup(Mode::Pages { bytes: 1_000 }, false);
    assert!(!down.source.list(down.ws).await.unwrap()[0].online);
}

#[tokio::test]
async fn without_a_directory_the_source_lists_nothing_and_finds_nothing() {
    let source = NodeSource::new(TargetDirectory::new());
    let ws = WorkspaceId::new();
    assert_eq!(
        source.list(ws).await.unwrap(),
        Vec::<ever_one_discovery_api::SourceRef>::new()
    );
    assert_eq!(
        source.scan(ws, "tgt_node", &ScanRequest::default()).await,
        Err(SourceError::NotFound)
    );
    let action = Action::new("unit:a.service", Verb::Status, Value::Null).with_resource("adp_1");
    assert_eq!(
        source.act(ws, "tgt_node", &action).await,
        Err(SourceError::NotFound)
    );
}

#[test]
fn the_agent_can_do_per_kind_what_its_providers_carry_out() {
    let source = NodeSource::new(TargetDirectory::new());
    let five = vec![
        Verb::Status,
        Verb::Logs,
        Verb::Start,
        Verb::Stop,
        Verb::Restart,
    ];
    assert_eq!(source.verbs("container"), five);
    assert_eq!(source.verbs("stack"), five);
    let mut unit = five;
    unit.push(Verb::Reload);
    assert_eq!(source.verbs("unit"), unit);
    for kind in ["site", "process", "database", "listener", "k8s.workload"] {
        assert!(source.verbs(kind).is_empty(), "{kind}");
    }
}

fn map() -> AliasMap {
    AliasMap::new(vec![Alias {
        resource: "adp_1".into(),
        kind: "unit".into(),
        native: "nginx.service".into(),
    }])
    .unwrap()
}

#[tokio::test]
async fn acting_hands_the_alias_map_over_then_sends_the_verb_with_who_and_the_plan() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    s.source
        .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
        .await
        .unwrap();
    let restart = Action::new("unit:nginx.service", Verb::Restart, Value::Null)
        .with_resource("adp_1")
        .with_principal("acc_1")
        .with_plan("adp_1");
    let answer = s.source.act(s.ws, "tgt_node", &restart).await.unwrap();
    assert_eq!(answer, json!({ "state": "running" }), "the agent's answer");
    let logs = Action::new("unit:nginx.service", Verb::Logs, json!({ "lines": 20 }))
        .with_resource("adp_1")
        .with_principal("acc_1")
        .with_plan("adp_1");
    s.source.act(s.ws, "tgt_node", &logs).await.unwrap();
    let sent = s.agent.sent.lock().unwrap().clone();
    assert_eq!(
        sent,
        vec![
            Sent {
                command: "adopted.aliases".into(),
                payload: json!({ "aliases": [
                    { "resource": "adp_1", "kind": "unit", "native": "nginx.service" }
                ] }),
                principal: None,
                plan: Some("adp_1".into()),
            },
            Sent {
                command: "adopted.restart".into(),
                payload: json!({ "resource": "adp_1" }),
                principal: Some("acc_1".into()),
                plan: Some("adp_1".into()),
            },
            Sent {
                command: "adopted.logs".into(),
                payload: json!({ "resource": "adp_1", "args": { "lines": 20 } }),
                principal: Some("acc_1".into()),
                plan: None,
            },
        ],
        "a read-only verb carries no plan"
    );
}

#[tokio::test]
async fn acting_on_a_place_that_is_not_the_workspaces_or_is_offline_sends_nothing() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let action = Action::new("unit:nginx.service", Verb::Restart, Value::Null)
        .with_resource("adp_1")
        .with_plan("adp_1");
    for (ws, id) in [
        (WorkspaceId::new(), "tgt_node"),
        (s.ws, "tgt_cluster"),
        (s.ws, "tgt_platform"),
    ] {
        assert_eq!(
            s.source.act(ws, id, &action).await,
            Err(SourceError::NotFound),
            "{id}"
        );
        assert_eq!(
            s.source.sync_aliases(ws, id, &map(), "adp_1", None).await,
            Err(SourceError::NotFound),
            "{id}"
        );
    }
    assert!(s.agent.sent.lock().unwrap().is_empty());
    let down = setup(Mode::Pages { bytes: 1_000 }, false);
    assert!(matches!(
        down.source.act(down.ws, "tgt_node", &action).await,
        Err(SourceError::Offline(_))
    ));
    assert!(matches!(
        down.source
            .sync_aliases(down.ws, "tgt_node", &map(), "adp_1", None)
            .await,
        Err(SourceError::Offline(_))
    ));
    assert!(down.agent.sent.lock().unwrap().is_empty());
    // Control: the workspace's own, linked server is acted on.
    assert!(s.source.act(s.ws, "tgt_node", &action).await.is_ok());
    // A verb the agent does not carry out in place, or an action without its object, is never sent.
    let exec = Action::new("container:x", Verb::Exec, Value::Null).with_resource("adp_1");
    assert!(matches!(
        s.source.act(s.ws, "tgt_node", &exec).await,
        Err(SourceError::Unsupported(_))
    ));
    let nameless = Action::new("container:x", Verb::Status, Value::Null);
    assert!(matches!(
        s.source.act(s.ws, "tgt_node", &nameless).await,
        Err(SourceError::Internal(_))
    ));
    assert_eq!(s.agent.sent.lock().unwrap().len(), 1, "the control only");
}

#[tokio::test]
async fn the_agents_refusal_of_a_verb_reaches_the_platform_as_the_sources() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let action = Action::new("container:shop-web", Verb::Stop, Value::Null)
        .with_resource("adp_1")
        .with_plan("adp_1");
    *s.agent.refuse.lock().unwrap() = Some(AgentCallError::Refused {
        code: "forbidden".into(),
        message: "this object was not adopted".into(),
    });
    assert_eq!(
        s.source.act(s.ws, "tgt_node", &action).await,
        Err(SourceError::Refused("this object was not adopted".into()))
    );
}

#[test]
fn every_refusal_code_and_link_failure_maps_to_one_source_error() {
    let refused = |code: &str| {
        act_refusal(
            "adopted.restart",
            AgentCallError::Refused {
                code: code.into(),
                message: format!("{code} said the agent"),
            },
        )
    };
    assert_eq!(
        refused("forbidden"),
        SourceError::Refused("forbidden said the agent".into())
    );
    assert_eq!(
        refused("unsupported"),
        SourceError::Unsupported("unsupported said the agent".into())
    );
    assert_eq!(
        refused("invalid"),
        SourceError::Invalid("invalid said the agent".into())
    );
    assert_eq!(
        refused("not_found"),
        SourceError::Refused("the object is gone: scan again".into())
    );
    assert_eq!(
        refused("failed"),
        SourceError::Refused("failed said the agent".into())
    );
    assert_eq!(
        refused("a_newer_code"),
        SourceError::Refused("a_newer_code said the agent".into())
    );
    let target = |e: TargetError| act_refusal("adopted.restart", AgentCallError::Target(e));
    for down in [
        TargetError::Unreachable("node srv_1 is unreachable".into()),
        TargetError::Transient("no answer in time".into()),
        TargetError::Capacity("busy".into()),
    ] {
        let got = target(down);
        assert!(
            matches!(got, SourceError::Offline(_)) && got.retryable(),
            "{got:?}"
        );
    }
    assert_eq!(
        target(TargetError::Unsupported("adopted.restart".into())),
        SourceError::Unsupported(CONTROL_OFF.into()),
        "a command the agent does not advertise: what the host's owner sets"
    );
    assert_eq!(
        act_refusal(
            "adopted.logs",
            AgentCallError::Target(TargetError::Unsupported("adopted.logs".into()))
        ),
        SourceError::Unsupported(READ_OFF.into())
    );
    assert!(matches!(
        target(TargetError::Invalid("no".into())),
        SourceError::Refused(_)
    ));
}

#[test]
fn a_linked_agent_is_a_place_coming_online_once_per_agent_process() {
    let source = NodeSource::new(TargetDirectory::new());
    assert_eq!(source.online_events(), &[LINKED_EVENT]);
    let ws = WorkspaceId::new();
    let event = json!({ "target": "tgt_1", "server": "srv_1", "workspace": ws.to_string(),
                        "boot": "boot-1" });
    let online = source.came_online(LINKED_EVENT, &event).unwrap();
    assert_eq!(
        (
            online.workspace,
            online.id.as_str(),
            online.session.as_str()
        ),
        (ws, "tgt_1", "boot-1")
    );
    // A platform target is no workspace's place; another event, or a malformed one, names none.
    let platform = json!({ "target": "tgt_1", "server": "srv_1", "workspace": null, "boot": "b" });
    assert!(source.came_online(LINKED_EVENT, &platform).is_none());
    assert!(
        source
            .came_online("compute.servers_changed", &event)
            .is_none()
    );
    let no_boot = json!({ "target": "tgt_1", "workspace": ws.to_string() });
    assert!(source.came_online(LINKED_EVENT, &no_boot).is_none());
}

/// A directory whose storage fails, quoting itself.
struct Broken;

#[async_trait]
impl TargetRegistrar for Broken {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        Err(OneError::internal("x"))
    }

    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        Ok(())
    }

    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        Err(OneError::internal("x"))
    }

    async fn link(&self, _target: &str) -> Result<Option<AgentLink>, OneError> {
        Err(OneError::internal(
            "relation p_compute.servers: password=hunter2",
        ))
    }

    async fn resolve(&self, _target: &str) -> Result<Option<TargetRow>, OneError> {
        Err(OneError::internal(
            "relation p_compute.targets: password=hunter2",
        ))
    }
}

#[tokio::test]
async fn a_directory_failure_is_a_fixed_sentence_never_the_storage_error() {
    let directory = TargetDirectory::new();
    directory.install(Arc::new(Broken)).unwrap();
    let got = NodeSource::new(directory)
        .scan(WorkspaceId::new(), "tgt_node", &ScanRequest::default())
        .await
        .unwrap_err();
    assert_eq!(
        got,
        SourceError::Internal("the target directory could not be read".into())
    );
    assert!(!got.to_string().contains("hunter2"));
}

#[tokio::test]
async fn an_agent_with_adopted_things_off_or_read_says_which_setting_allows_the_verb() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let on = |verb: Verb| {
        Action::new("container:shop-web", verb, Value::Null)
            .with_resource("adp_1")
            .with_plan("adp_1")
    };
    // Off (the default): nothing of adopted.* is advertised.
    *s.agent.adopted.lock().unwrap() = "off";
    assert_eq!(
        s.source
            .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
            .await,
        Err(SourceError::Unsupported(READ_OFF.into()))
    );
    for verb in [Verb::Status, Verb::Logs] {
        assert_eq!(
            s.source.act(s.ws, "tgt_node", &on(verb)).await,
            Err(SourceError::Unsupported(READ_OFF.into())),
            "{verb:?}"
        );
    }
    for verb in [Verb::Start, Verb::Stop, Verb::Restart, Verb::Reload] {
        assert_eq!(
            s.source.act(s.ws, "tgt_node", &on(verb)).await,
            Err(SourceError::Unsupported(CONTROL_OFF.into())),
            "{verb:?}"
        );
    }
    assert!(READ_OFF.contains("ONE_AGENT_ADOPTED=read or control"));
    assert!(CONTROL_OFF.contains("ONE_AGENT_ADOPTED=control") && !CONTROL_OFF.contains("read"));
    // Read: the map, status and logs pass; a change is still refused with the control sentence.
    *s.agent.adopted.lock().unwrap() = "read";
    assert!(
        s.source
            .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
            .await
            .is_ok()
    );
    assert!(
        s.source
            .act(s.ws, "tgt_node", &on(Verb::Status))
            .await
            .is_ok()
    );
    assert_eq!(
        s.source.act(s.ws, "tgt_node", &on(Verb::Restart)).await,
        Err(SourceError::Unsupported(CONTROL_OFF.into()))
    );
    // Control (the control case): every verb is carried out.
    *s.agent.adopted.lock().unwrap() = "control";
    assert!(
        s.source
            .act(s.ws, "tgt_node", &on(Verb::Restart))
            .await
            .is_ok()
    );
    // A command the agent has and cannot do to this object keeps the agent's own sentence.
    *s.agent.refuse.lock().unwrap() = Some(AgentCallError::Refused {
        code: "unsupported".into(),
        message: "no container engine here".into(),
    });
    assert_eq!(
        s.source.act(s.ws, "tgt_node", &on(Verb::Restart)).await,
        Err(SourceError::Unsupported("no container engine here".into()))
    );
}

#[tokio::test]
async fn an_alias_map_the_node_will_not_take_is_refused_with_its_reasons() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let why = "1 of 1 aliases are refused, and the map is unchanged: alias 0 (adp_1 → unit:nginx.service): this node did not find it";
    *s.agent.refuse_aliases.lock().unwrap() = Some(AgentCallError::Refused {
        code: "forbidden".into(),
        message: why.into(),
    });
    assert_eq!(
        s.source
            .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
            .await,
        Err(SourceError::Refused(why.into()))
    );
    // Control: once the node takes the map again, so does the source.
    *s.agent.refuse_aliases.lock().unwrap() = None;
    assert!(
        s.source
            .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
            .await
            .is_ok()
    );
    // An object renamed or removed since the last scan is "scan again".
    assert_eq!(
        act_refusal(
            "adopted.restart",
            AgentCallError::Refused {
                code: "not_found".into(),
                message: "the adopted object is not at this place any more".into(),
            }
        ),
        SourceError::Refused("the object is gone: scan again".into())
    );
}

#[tokio::test]
async fn a_change_sent_and_not_answered_is_unconfirmed_and_a_named_act_keeps_its_key() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let on = |verb: Verb| {
        Action::new("container:shop-web", verb, Value::Null)
            .with_resource("adp_1")
            .with_plan("adp_1")
    };
    *s.agent.refuse.lock().unwrap() = Some(AgentCallError::Unconfirmed(
        "no answer from node srv_1 in time".into(),
    ));
    // A change may have run: not offered as a retry.
    let got = s.source.act(s.ws, "tgt_node", &on(Verb::Restart)).await;
    assert!(matches!(&got, Err(SourceError::Unconfirmed(_))), "{got:?}");
    assert!(!got.unwrap_err().retryable());
    // Control: a read asked again is harmless, so it is offline (retryable).
    let got = s.source.act(s.ws, "tgt_node", &on(Verb::Status)).await;
    assert!(matches!(&got, Err(SourceError::Offline(_))), "{got:?}");
    // The same act key is the same idempotency key at the agent; no key is a new one each time.
    *s.agent.refuse.lock().unwrap() = None;
    let named = on(Verb::Restart).with_key("adp_1:restart:r-1");
    s.source.act(s.ws, "tgt_node", &named).await.unwrap();
    s.source.act(s.ws, "tgt_node", &named).await.unwrap();
    s.source
        .act(s.ws, "tgt_node", &on(Verb::Restart))
        .await
        .unwrap();
    s.source
        .act(s.ws, "tgt_node", &on(Verb::Restart))
        .await
        .unwrap();
    let keys = s.agent.keys.lock().unwrap().clone();
    let last = &keys[keys.len() - 4..];
    assert_eq!(last[0], last[1], "a retry of a named act re-attaches");
    assert_ne!(last[2], last[3], "control: unnamed acts are new acts");
    // The map is handed over with who caused it.
    s.source
        .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", Some("acc_9"))
        .await
        .unwrap();
    let sent = s.agent.sent.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        (sent.command.as_str(), sent.principal.as_deref()),
        ("adopted.aliases", Some("acc_9"))
    );
}

#[tokio::test]
async fn what_the_agent_offers_rides_on_its_scans_and_its_answers_to_a_map() {
    // On a scan: what the agent says, as it says it.
    let offer = InPlaceOffer {
        allows: "read".into(),
        verbs: [(
            "container".to_owned(),
            vec!["status".to_owned(), "logs".to_owned()],
        )]
        .into(),
        ..InPlaceOffer::default()
    };
    let mut found = inventory(40);
    found.in_place = Some(offer.clone());
    let s = setup_with(Mode::Pages { bytes: 1_500 }, true, found);
    let got = s
        .source
        .scan(s.ws, "tgt_node", &ScanRequest::default())
        .await
        .unwrap();
    assert_eq!(got.in_place, Some(offer));
    // In the answer to a map: the entries it dropped, each with why, and what it offers.
    *s.agent.aliases_answer.lock().unwrap() = Some(json!({
        "aliases": 0,
        "refused": [{ "resource": "adp_1", "why": "a part of the host itself" }],
        "allows": "control",
        "verbs": { "unit": ["status", "logs", "start", "stop", "restart", "teleport"] },
    }));
    let synced = s
        .source
        .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
        .await
        .unwrap();
    assert_eq!(synced.refused("adp_1"), Some("a part of the host itself"));
    let offer = synced.offer.unwrap();
    assert_eq!(offer.allows, "control");
    assert_eq!(
        offer.verbs("unit"),
        vec![
            Verb::Status,
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart
        ],
        "a verb this side does not know is not offered"
    );
    assert!(!offer.unlogged, "not said");
    // Control without a usable state directory says so.
    *s.agent.aliases_answer.lock().unwrap() = Some(json!({
        "aliases": 1,
        "refused": [],
        "allows": "control",
        "verbs": { "unit": ["status", "logs"] },
        "unlogged": true,
    }));
    let unlogged = s
        .source
        .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
        .await
        .unwrap()
        .offer
        .unwrap();
    assert!(unlogged.unlogged, "{unlogged:?}");
    // An agent older than the per-entry answer says no offer: its verbs did not follow its
    // owner's setting.
    *s.agent.aliases_answer.lock().unwrap() =
        Some(json!({ "aliases": 1, "verbs": { "unit": ["status", "restart"] } }));
    let old = s
        .source
        .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
        .await
        .unwrap();
    assert_eq!(old.offer, None);
    assert_eq!(
        old.refused,
        Vec::<ever_one_discovery_api::RefusedAlias>::new()
    );
}

/// Each entry of the agent's list of dropped entries is read on
/// its own, so one malformed entry does not throw the others away; a resource is cleaned and
/// bounded like the reason.
#[tokio::test]
async fn one_malformed_dropped_entry_leaves_the_others_and_a_resource_is_bounded() {
    let s = setup(Mode::Pages { bytes: 1_500 }, true);
    let long = format!("adp_2\u{7}{}", "é".repeat(300));
    *s.agent.aliases_answer.lock().unwrap() = Some(json!({
        "aliases": 0,
        "refused": [
            { "resource": "adp_1", "why": "a part of the host itself" },
            { "resource": 7, "why": "not a name" },
            "not an entry",
            { "why": "no resource" },
            { "resource": "\u{7}", "why": "nothing left of its name" },
            { "resource": long, "why": "a long name" },
        ],
        "allows": "control",
        "verbs": {},
    }));
    let synced = s
        .source
        .sync_aliases(s.ws, "tgt_node", &map(), "adp_1", None)
        .await
        .unwrap();
    assert_eq!(synced.refused("adp_1"), Some("a part of the host itself"));
    assert_eq!(synced.refused.len(), 2, "{:?}", synced.refused);
    let bounded = &synced.refused[1];
    assert!(bounded.resource.starts_with("adp_2é"), "{bounded:?}");
    assert!(!bounded.resource.chars().any(char::is_control));
    assert!(bounded.resource.len() <= ever_one_discovery_api::adopt::MAX_ALIAS_FIELD);
    assert_eq!(bounded.why, "a long name");
    assert_eq!(synced.offer.unwrap().allows, "control", "the offer stands");
}

#[test]
fn a_verb_a_server_does_not_offer_is_said_with_what_would_allow_it() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    assert!(
        s.source.verbs_from_place(),
        "a server's verbs are its agent's to say"
    );
    assert_eq!(
        s.source.not_offered("container", Verb::Status, "off"),
        READ_OFF
    );
    // A verb that changes what runs needs control, whatever reading needs.
    assert_eq!(
        s.source.not_offered("container", Verb::Stop, "off"),
        CONTROL_OFF
    );
    assert_eq!(
        s.source.not_offered("container", Verb::Stop, "read"),
        CONTROL_OFF
    );
    // Allowed, and still not offered: the agent cannot do it there.
    let cannot = s.source.not_offered("unit", Verb::Reload, "control");
    assert!(cannot.contains("cannot reload a unit"), "{cannot}");
    assert!(!cannot.contains("ONE_AGENT_ADOPTED"), "{cannot}");
    // An agent that never said: update it.
    assert_eq!(s.source.not_offered("unit", Verb::Status, ""), NOT_SAID);
}

/// Control allowed, but the agent has no usable state directory, so
/// it offers reading only and says so: the sentence for a change names `ONE_AGENT_STATE`, not
/// `ONE_AGENT_ADOPTED`; every other answer is the one `not_offered` gives for what it allows.
#[test]
fn control_without_a_state_directory_names_the_state_directory() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let offer = |allows: &str, unlogged: bool| InPlaceOffer {
        allows: allows.into(),
        unlogged,
        ..InPlaceOffer::default()
    };
    for verb in [Verb::Start, Verb::Stop, Verb::Restart, Verb::Reload] {
        let why = s
            .source
            .not_offered_by("container", verb, &offer("control", true));
        assert_eq!(why, NO_STATE_DIR, "{verb:?}");
        assert!(why.contains("ONE_AGENT_STATE") && !why.contains("ONE_AGENT_ADOPTED"));
    }
    // The control: with a state directory, or for reading, or with control not allowed, the
    // sentence is what it was.
    assert_eq!(
        s.source
            .not_offered_by("unit", Verb::Reload, &offer("control", false)),
        s.source.not_offered("unit", Verb::Reload, "control")
    );
    assert_eq!(
        s.source
            .not_offered_by("unit", Verb::Status, &offer("control", true)),
        s.source.not_offered("unit", Verb::Status, "control")
    );
    assert_eq!(
        s.source
            .not_offered_by("container", Verb::Stop, &offer("read", true)),
        CONTROL_OFF
    );
}

/// Spec 025 decision 14: an agent that has not pinned this platform's command key takes no map
/// and offers nothing; the sentence for every verb its owner allows says it has no certificate
/// yet (before `ONE_AGENT_STATE`), and a verb its owner does not allow keeps its own sentence.
#[test]
fn an_agent_without_a_certificate_says_so_for_every_verb_its_owner_allows() {
    let s = setup(Mode::Pages { bytes: 1_000 }, true);
    let offer = |allows: &str| InPlaceOffer {
        allows: allows.into(),
        unsigned: true,
        unlogged: allows == "control",
        ..InPlaceOffer::default()
    };
    for verb in [
        Verb::Status,
        Verb::Logs,
        Verb::Start,
        Verb::Stop,
        Verb::Reload,
    ] {
        let why = s
            .source
            .not_offered_by("container", verb, &offer("control"));
        assert_eq!(why, NO_CERTIFICATE, "{verb:?}");
    }
    for verb in [Verb::Status, Verb::Logs] {
        let why = s.source.not_offered_by("container", verb, &offer("read"));
        assert_eq!(why, NO_CERTIFICATE, "{verb:?}");
    }
    assert!(NO_CERTIFICATE.contains("no certificate") && !NO_CERTIFICATE.contains("ONE_AGENT"));
    // The control: what the owner does not allow keeps its sentence, and a place that has its
    // certificate is told what it was told before.
    assert_eq!(
        s.source
            .not_offered_by("container", Verb::Stop, &offer("read")),
        CONTROL_OFF
    );
    assert_eq!(
        s.source
            .not_offered_by("container", Verb::Status, &offer("off")),
        READ_OFF
    );
    let signed = InPlaceOffer {
        unsigned: false,
        ..offer("control")
    };
    assert_eq!(
        s.source.not_offered_by("container", Verb::Stop, &signed),
        NO_STATE_DIR
    );
}

// ── A server's change, said as its place ──────────────────────────────────────────────────────

/// Hears what is said into the changes slot.
#[derive(Default)]
struct Heard(Mutex<Vec<ever_one_discovery_api::PlaceChanged>>);

impl ever_one_discovery_api::ChangeListener for Heard {
    fn changed(&self, place: ever_one_discovery_api::PlaceChanged) {
        self.0.lock().unwrap().push(place);
    }
}

impl Heard {
    fn places(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.id.clone())
            .collect()
    }
}

/// A target directory whose servers are looked up one at a time, as the test lets them.
struct Gated {
    rows: Vec<TargetRow>,
    gate: Arc<tokio::sync::Semaphore>,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl TargetRegistrar for Gated {
    async fn create(&self, _draft: TargetDraft) -> Result<String, OneError> {
        Err(OneError::internal("not in this test"))
    }

    async fn remove(&self, _target: &str) -> Result<(), OneError> {
        Ok(())
    }

    async fn issue_agent_enrollment(
        &self,
        _target: &str,
        _role: AgentRole,
    ) -> Result<SingleUseToken, OneError> {
        Err(OneError::internal("not in this test"))
    }

    async fn link(&self, _target: &str) -> Result<Option<AgentLink>, OneError> {
        Ok(None)
    }

    async fn of_server(&self, server: &str) -> Result<Option<TargetRow>, OneError> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.gate.acquire().await.unwrap().forget();
        Ok(self
            .rows
            .iter()
            .find(|r| r.config["server_id"] == server)
            .cloned())
    }
}

/// An `inventory.changed` event (or another kind).
fn said(kind: &str) -> ever_one_node_proto::frame::Event {
    ever_one_node_proto::frame::Event {
        kind: kind.to_owned(),
        at_ms: 0,
        task: None,
        data: Value::Null,
    }
}

/// Waits until `heard` holds `n` places (the lookups run in tasks of their own).
async fn heard_by(heard: &Heard, n: usize) {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        while heard.places().len() < n {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never {n} places: {:?}", heard.places()));
}

/// Waits until `registry` was asked `n` times (the lookups run in tasks of their own).
async fn until_asked(registry: &Gated, n: usize) {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        while registry.asked.load(std::sync::atomic::Ordering::SeqCst) < n {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never asked {n} times"));
}

/// Waits until `sink` looks nothing up.
async fn until_looked_up(sink: &super::changes::ChangeSink) {
    tokio::time::timeout(std::time::Duration::from_mins(1), async {
        while sink.looking_up() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("still looking {} servers up", sink.looking_up()));
}

/// Spec 080: an agent's `inventory.changed` is said into the changes slot as the place its
/// server is: the server's node target, of its workspace. A platform server is no place, nor is a
/// server without a target, and another event is not a change. While a server is looked up, more
/// of its events are the same change: one lookup, one place said.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agents_change_is_said_as_the_place_its_server_is() {
    use ever_one_discovery_api::{CHANGED_EVENT, Changes};
    use ever_one_node_proto::NodeSink as _;

    let ws = WorkspaceId::new();
    let mut node = TargetRow::new("tgt_node", TargetKind::Node, "box");
    node.workspace = Some(ws);
    node.config = json!({ "server_id": "srv_node" });
    let mut platform = TargetRow::new("tgt_platform", TargetKind::Node, "shared");
    platform.config = json!({ "server_id": "srv_platform" });
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let registry = Arc::new(Gated {
        rows: vec![node, platform],
        gate: gate.clone(),
        asked: std::sync::atomic::AtomicUsize::new(0),
    });
    let directory = TargetDirectory::new();
    directory.install(registry.clone()).unwrap();
    let changes = Changes::new();
    let heard = Arc::new(Heard::default());
    assert!(changes.listen(heard.clone()).unwrap());
    let sink = super::changes::ChangeSink::new(directory, changes);

    // Not a change: nothing is looked up.
    sink.event("srv_node", &said("facts"));
    // A burst of the same server's changes while it is looked up: one lookup.
    for _ in 0..10 {
        sink.event("srv_node", &said(CHANGED_EVENT));
    }
    // Waited for, not slept on.
    until_asked(&registry, 1).await;
    assert_eq!(sink.looking_up(), 1, "one server looked up");
    assert_eq!(registry.asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    gate.add_permits(100);
    heard_by(&heard, 1).await;
    let first = heard.0.lock().unwrap()[0].clone();
    assert_eq!(
        (first.workspace, first.kind, first.id.as_str()),
        (ws, "node", "tgt_node")
    );
    // Looked up again once the last lookup said its place.
    sink.event("srv_node", &said(CHANGED_EVENT));
    heard_by(&heard, 2).await;
    // A platform server and an unknown one are no place.
    sink.event("srv_platform", &said(CHANGED_EVENT));
    sink.event("srv_gone", &said(CHANGED_EVENT));
    until_asked(&registry, 4).await;
    until_looked_up(&sink).await;
    assert_eq!(registry.asked.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert_eq!(heard.places(), ["tgt_node", "tgt_node"]);
}

/// While nobody listens (the platform does not scan on change), an agent's
/// `inventory.changed` is not looked up.
#[tokio::test]
async fn a_change_nobody_listens_to_is_not_looked_up() {
    use ever_one_discovery_api::{CHANGED_EVENT, Changes};
    use ever_one_node_proto::NodeSink as _;

    let mut node = TargetRow::new("tgt_node", TargetKind::Node, "box");
    node.workspace = Some(WorkspaceId::new());
    node.config = json!({ "server_id": "srv_node" });
    let registry = Arc::new(Gated {
        rows: vec![node],
        gate: Arc::new(tokio::sync::Semaphore::new(100)),
        asked: std::sync::atomic::AtomicUsize::new(0),
    });
    let directory = TargetDirectory::new();
    directory.install(registry.clone()).unwrap();
    let changes = Changes::new();
    let sink = super::changes::ChangeSink::new(directory, changes.clone());
    sink.event("srv_node", &said(CHANGED_EVENT));
    assert_eq!(sink.looking_up(), 0, "nothing looked up");
    tokio::task::yield_now().await;
    assert_eq!(registry.asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    // Known-good control: once the platform listens, the same event is looked up.
    let heard = Arc::new(Heard::default());
    assert!(changes.listen(heard.clone()).unwrap());
    sink.event("srv_node", &said(CHANGED_EVENT));
    heard_by(&heard, 1).await;
    assert_eq!(registry.asked.load(std::sync::atomic::Ordering::SeqCst), 1);
}
