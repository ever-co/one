use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_discovery_api::inventory::Role;
use ever_one_discovery_api::{
    ActError, Alias, AliasMap, InPlace, InPlaceSet, Inventory, Item, ProbeReport, ProbeStatus,
    ScanRequest, Scanner, Verb,
};
use ever_one_node_proto::command::{Command, Outcome};
use serde_json::{Value, json};

use super::{
    ACTIONS_LOG, ALIASES_FILE, Act, Adopted, AuditLine, BACK_OFF_AFTER, Kept, Mode, Phase,
    RESCAN_AFTER, Replace, SCAN_MAX_AGE, Scanned, Settings, SignedUnder, advertising,
    advertising_under, audit_line, handlers, rfc3339,
};
use crate::link::CommandHandler;

/// A provider of containers (found by the `engine` probe) that records every act; it fails, or
/// never answers, when told to. With `units`, a provider of services (the `units` probe).
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(String, Verb, Value)>>,
    failing: bool,
    hanging: bool,
    units: bool,
}

impl Recorder {
    fn calls(&self) -> Vec<(String, Verb, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl InPlace for Recorder {
    fn kinds(&self) -> Vec<&'static str> {
        vec![if self.units { "unit" } else { "container" }]
    }

    fn probes(&self) -> Vec<&'static str> {
        vec![if self.units { "units" } else { "engine" }]
    }

    fn verbs(&self, _kind: &str) -> Vec<Verb> {
        vec![
            Verb::Status,
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart,
        ]
    }

    fn admit(&self, alias: &Alias, _item: &Item) -> Result<(), String> {
        if alias.native == "agent" {
            return Err("the container this agent runs in".into());
        }
        Ok(())
    }

    async fn act(
        &self,
        alias: &Alias,
        verb: Verb,
        args: &Value,
        _deadline: Option<Instant>,
    ) -> Result<Value, ActError> {
        self.calls
            .lock()
            .unwrap()
            .push((alias.native.clone(), verb, args.clone()));
        if self.hanging {
            std::future::pending::<()>().await;
        }
        if self.failing {
            return Err(ActError::Failed {
                message: "the engine answered 500".into(),
                output_tail: vec!["shop-web: could not stop".into()],
            });
        }
        Ok(json!({ "state": "running", "verb": verb.as_str() }))
    }
}

/// A scanner that finds a fixed set of items and counts its scans.
struct Found {
    items: Vec<Item>,
    scans: AtomicUsize,
}

#[async_trait]
impl Scanner for Found {
    fn probes(&self) -> Vec<String> {
        vec!["fixed".into()]
    }

    async fn scan(&self, _request: &ScanRequest) -> Inventory {
        self.scans.fetch_add(1, Ordering::SeqCst);
        Inventory::assemble(1, 2, vec![], self.items.clone())
    }
}

fn role(class: &str) -> Role {
    Role {
        class: class.into(),
        product: None,
        version: None,
        confidence: 90,
    }
}

/// What this node finds: two containers of a person, one stack, one service, and things that
/// may never be adopted.
fn found() -> Arc<Found> {
    let mut managed = Item::new("container", "ever-web", "ever-web");
    managed.managed = true;
    let mut system = Item::new("container", "kube-proxy", "kube-proxy");
    system.role = Some(role("system"));
    Arc::new(Found {
        items: vec![
            Item::new("container", "shop-web", "shop-web"),
            Item::new("container", "shop-api", "shop-api"),
            Item::new("container", "agent", "agent"),
            Item::new("unit", "shop.service", "shop"),
            Item::new("unit", "sshd.service", "sshd"),
            Item::new("listener", "tcp/0.0.0.0:22", "22"),
            managed,
            system,
        ],
        scans: AtomicUsize::new(0),
    })
}

/// What the tests' commands were verified under: One's command key this node pinned, and the
/// node ([`crate::identity::signer_id`]).
const SIGNER: &str = "srv_1/ed25519:0123456789abcdef0123456789abcdef";

/// A command verified under the key this node pinned.
#[allow(
    clippy::unnecessary_wraps,
    reason = "a `SignedUnder`: what the runtime verified, here always a key"
)]
fn signed() -> Option<String> {
    Some(SIGNER.to_owned())
}

/// A command verified under another key, or for another node: the node enrolled again, or One's
/// key changed.
#[allow(
    clippy::unnecessary_wraps,
    reason = "a `SignedUnder`: what the runtime verified, here always a key"
)]
fn other_key() -> Option<String> {
    Some("srv_1/ed25519:fedcba9876543210fedcba9876543210".to_owned())
}

/// Nothing pinned: the node has no certificate from its Ever One yet.
fn unpinned() -> Option<String> {
    None
}

/// `adopted`, told that every command it handles was verified under `under`.
fn signed_by(mut adopted: Adopted, under: SignedUnder) -> Adopted {
    adopted.signed_under = under;
    adopted
}

/// An agent whose host's owner allows control, on commands verified under the pinned key.
fn control(set: InPlaceSet, scanner: Arc<dyn Scanner>, dir: Option<PathBuf>) -> Adopted {
    signed_by(Adopted::new(set, scanner, dir, Mode::Control), signed)
}

/// The rescan interval of the tests about it. It is minutes long and a test makes the kept scan
/// older ([`age`]) instead of waiting, so a machine that stands still for a while between two steps
/// ends no interval a test is still inside.
const INTERVAL: Duration = Duration::from_mins(2);

/// Makes the scan `adopted` keeps `by` older, as if that much time had passed.
async fn age(adopted: &Adopted, by: Duration) {
    let mut scanned = adopted.scanned.lock().await;
    let last = scanned.take().expect("a kept scan");
    *scanned = Some(Arc::new(Scanned {
        at: last
            .at
            .checked_sub(by)
            .expect("a clock that began before it"),
        inventory: last.inventory.clone(),
        unfinished: last.unfinished.clone(),
        sought: last.sought.clone(),
    }));
}

/// A scanner whose findings a test changes, and whose one probe fails when told to.
struct Live {
    items: Mutex<Vec<Item>>,
    failing: AtomicBool,
    scans: AtomicUsize,
}

impl Live {
    fn add(&self, name: &str) {
        self.items
            .lock()
            .unwrap()
            .push(Item::new("container", name, name));
    }

    fn scans(&self) -> usize {
        self.scans.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Scanner for Live {
    fn probes(&self) -> Vec<String> {
        vec!["engine".into()]
    }

    async fn scan(&self, _request: &ScanRequest) -> Inventory {
        self.scans.fetch_add(1, Ordering::SeqCst);
        let failing = self.failing.load(Ordering::SeqCst);
        let report = ProbeReport {
            id: "engine".into(),
            version: 1,
            status: if failing {
                ProbeStatus::Failed
            } else {
                ProbeStatus::Ok
            },
            items: 0,
            took_ms: 1,
            note: failing.then(|| "the engine did not answer".to_owned()),
        };
        Inventory::assemble(1, 2, vec![report], self.items.lock().unwrap().clone())
    }
}

/// A scanner that finds the containers `names`.
fn live(names: &[&str]) -> Arc<Live> {
    let scanner = Arc::new(Live {
        items: Mutex::new(Vec::new()),
        failing: AtomicBool::new(false),
        scans: AtomicUsize::new(0),
    });
    for name in names {
        scanner.add(name);
    }
    scanner
}

/// A scanner whose `engine` probe hangs on every scan until its deadline (`takes`, then
/// `timed_out`, having found no container), while its `units` probe finishes: a host whose
/// engine socket is stuck. While `answering`, the engine answers at once with `shop-web`.
struct Hung {
    takes: Duration,
    scans: AtomicUsize,
    answering: AtomicBool,
}

impl Hung {
    fn scans(&self) -> usize {
        self.scans.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Scanner for Hung {
    fn probes(&self) -> Vec<String> {
        vec!["engine".into(), "units".into()]
    }

    async fn scan(&self, _request: &ScanRequest) -> Inventory {
        self.scans.fetch_add(1, Ordering::SeqCst);
        let answering = self.answering.load(Ordering::SeqCst);
        if !answering {
            tokio::time::sleep(self.takes).await;
        }
        let report = |id: &str, status, note: Option<&str>| ProbeReport {
            id: id.into(),
            version: 1,
            status,
            items: 0,
            took_ms: 1,
            note: note.map(str::to_owned),
        };
        let mut items = vec![
            Item::new("unit", "shop.service", "shop"),
            Item::new("unit", "shop-worker.service", "shop-worker"),
            Item::new("unit", "sshd.service", "sshd"),
        ];
        let engine = if answering {
            items.push(Item::new("container", "shop-web", "shop-web"));
            report("engine", ProbeStatus::Ok, None)
        } else {
            report(
                "engine",
                ProbeStatus::TimedOut,
                Some("the engine did not answer in time"),
            )
        };
        Inventory::assemble(
            1,
            2,
            vec![engine, report("units", ProbeStatus::Ok, None)],
            items,
        )
    }
}

fn hung(takes: Duration) -> Arc<Hung> {
    Arc::new(Hung {
        takes,
        scans: AtomicUsize::new(0),
        answering: AtomicBool::new(false),
    })
}

/// A provider of containers and one of services.
fn containers_and_units() -> (Arc<Recorder>, Arc<Recorder>, InPlaceSet) {
    let containers = Arc::new(Recorder::default());
    let units = Arc::new(Recorder {
        units: true,
        ..Recorder::default()
    });
    let set = InPlaceSet::new()
        .with(containers.clone())
        .with(units.clone());
    (containers, units, set)
}

/// The value of an answer that is `ok`.
fn answer(outcome: &Outcome) -> &Value {
    match outcome {
        Outcome::Ok { value } => value,
        other => panic!("not ok: {other:?}"),
    }
}

fn command(name: &str, payload: Value, plan: Option<&str>) -> Command {
    Command {
        id: "cmd_1".into(),
        key: "k1".into(),
        name: name.into(),
        payload,
        expires_at_ms: None,
        principal: Some("acc_jane".into()),
        plan: plan.map(str::to_owned),
        sig: None,
    }
}

fn map(entries: &[(&str, &str, &str)]) -> Value {
    json!({ "aliases": entries
        .iter()
        .map(|(resource, kind, native)| json!({"resource": resource, "kind": kind, "native": native}))
        .collect::<Vec<_>>() })
}

fn state_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ever-one-agent-adopted-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    // Owner-only, as the agent requires of its state directory.
    ever_one_adopted::files::prepare_dir(&dir).unwrap();
    dir
}

/// An agent over `recorder` whose map is `res_web → shop-web`, `res_svc → shop.service`.
async fn agent(recorder: &Arc<Recorder>, dir: Option<PathBuf>) -> Adopted {
    let adopted = control(InPlaceSet::new().with(recorder.clone()), found(), dir);
    let replaced = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[
                ("res_web", "container", "shop-web"),
                ("res_svc", "unit", "shop.service"),
            ]),
            Some("pln_1"),
        ))
        .await;
    assert!(matches!(replaced, Outcome::Ok { .. }), "{replaced:?}");
    adopted
}

fn act(resource: &str) -> Value {
    json!({ "resource": resource })
}

fn code(outcome: &Outcome) -> &str {
    match outcome {
        Outcome::Error { code, .. } => code.as_str(),
        Outcome::Ok { .. } => "ok",
        Outcome::Accepted { .. } => "accepted",
    }
}

fn message(outcome: &Outcome) -> &str {
    match outcome {
        Outcome::Error { message, .. } => message,
        _ => "",
    }
}

fn log_of(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join(ACTIONS_LOG)).unwrap_or_default()
}

#[test]
fn the_mode_is_off_unless_the_hosts_owner_says_read_or_control() {
    let env = |value: Option<&str>| {
        let mut env = BTreeMap::new();
        if let Some(value) = value {
            env.insert("ONE_AGENT_ADOPTED".to_owned(), value.to_owned());
        }
        env
    };
    assert_eq!(Mode::from_env(&env(None)), Mode::Off);
    assert_eq!(Mode::from_env(&env(Some(""))), Mode::Off);
    assert_eq!(Mode::from_env(&env(Some("read"))), Mode::Read);
    assert_eq!(Mode::from_env(&env(Some(" Control "))), Mode::Control);
    assert_eq!(Mode::from_env(&env(Some("on"))), Mode::Off, "a typo is off");
    assert_eq!(Mode::from_env(&env(Some("off"))), Mode::Off);
    // Off creates no directory and keeps none.
    let settings = Settings::from_env(
        &env(None),
        Some(std::path::Path::new("/srv")),
        std::path::Path::new("/"),
    );
    assert_eq!(settings, Settings::default());
    let read = Settings::from_env(
        &env(Some("read")),
        Some(std::path::Path::new("/srv")),
        std::path::Path::new("/"),
    );
    assert_eq!(
        read.state_dir.as_deref(),
        Some(std::path::Path::new("/srv"))
    );
}

#[test]
fn each_mode_advertises_its_own_commands() {
    let names = |mode: Mode| {
        handlers(
            InPlaceSet::new(),
            found(),
            Settings {
                mode,
                ..Settings::default()
            },
        )
        .names()
    };
    assert!(
        names(Mode::Off).is_empty(),
        "off: the platform is told `unsupported`"
    );
    assert_eq!(
        names(Mode::Read),
        vec!["adopted.aliases", "adopted.logs", "adopted.status"]
    );
    let control = names(Mode::Control);
    assert_eq!(
        control,
        vec![
            "adopted.aliases",
            "adopted.logs",
            "adopted.reload",
            "adopted.restart",
            "adopted.start",
            "adopted.status",
            "adopted.stop",
        ]
    );
    for name in &control {
        assert_eq!(
            ever_one_node_proto::command::owner_of(name),
            Some("H59"),
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_alias_this_node_will_not_act_on_is_dropped_named_and_the_rest_stays_in_force() {
    let recorder = Arc::new(Recorder::default());
    let scanner = found();
    let adopted = control(
        InPlaceSet::new().with(recorder.clone()),
        scanner.clone(),
        None,
    );
    let good = ("res_web", "container", "shop-web");
    for (bad, reason) in [
        (("res_x", "container", "nowhere"), "did not find it"),
        (("res_x", "unit", "sshd.service"), "part of the host itself"),
        (
            ("res_x", "listener", "tcp/0.0.0.0:22"),
            "kind cannot be adopted",
        ),
        (("res_x", "container", "ever-web"), "Ever One manages it"),
        (("res_x", "container", "kube-proxy"), "part of the system"),
        (
            ("res_x", "container", "agent"),
            "the container this agent runs in",
        ),
        (("res_x", "container", "shop web"), "cannot be matched"),
    ] {
        let outcome = adopted
            .replace(&command("adopted.aliases", map(&[good, bad]), Some("p")))
            .await;
        // The map is taken without the entry, and the answer names it with why.
        assert_eq!(code(&outcome), "ok", "{bad:?}: {outcome:?}");
        let value = answer(&outcome);
        assert_eq!(value["aliases"], 1, "{bad:?}: {value}");
        assert_eq!(
            value["refused"].as_array().map(Vec::len),
            Some(1),
            "{bad:?}: {value}"
        );
        assert_eq!(value["refused"][0]["resource"], "res_x", "{bad:?}");
        let why = value["refused"][0]["why"].as_str().unwrap();
        assert!(why.contains(reason), "{bad:?}: {why}");
        assert!(
            adopted.aliases().map.lookup("res_web").is_some(),
            "{bad:?}: the rest of the map is in force"
        );
        assert!(adopted.aliases().map.lookup("res_x").is_none(), "{bad:?}");
    }
    // The entry kept answers; the one dropped is refused like anything never adopted.
    let kept = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    assert_eq!(code(&kept), "ok");
    let dropped = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_x"), None),
            None,
        )
        .await;
    assert_eq!(code(&dropped), "forbidden");
    // Several are each named; a map of refused entries only leaves an empty map in force.
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[("a", "unit", "sshd.service"), ("b", "container", "nowhere")]),
            Some("p"),
        ))
        .await;
    let value = answer(&outcome);
    assert_eq!(value["aliases"], 0);
    assert_eq!(
        value["refused"].as_array().map(Vec::len),
        Some(2),
        "{value}"
    );
    assert!(adopted.aliases().map.is_empty());
    // Known-good control: what was found and may be adopted is taken whole, with one scan for
    // all (a miss within `RESCAN_AFTER` of the last scan is not scanned again).
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[good, ("res_svc", "unit", "shop.service")]),
            Some("p"),
        ))
        .await;
    assert_eq!(answer(&outcome)["refused"], json!([]));
    assert_eq!(adopted.aliases().map.len(), 2);
    assert_eq!(
        scanner.scans.load(Ordering::SeqCst),
        1,
        "a recent scan is reused"
    );
    assert!(
        recorder.calls().len() == 1,
        "adopting acts on nothing; only the status asked for ran"
    );
}

#[tokio::test]
async fn a_dropped_entry_is_logged_with_how_many_were_dropped() {
    let dir = state_dir("dropped");
    let recorder = Arc::new(Recorder::default());
    let adopted = control(
        InPlaceSet::new().with(recorder.clone()),
        found(),
        Some(dir.clone()),
    );
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[
                ("res_web", "container", "shop-web"),
                ("res_ssh", "unit", "sshd.service"),
            ]),
            Some("p"),
        ))
        .await;
    assert_eq!(code(&outcome), "ok");
    let log = log_of(&dir);
    let started = log.lines().next().unwrap();
    assert!(
        started.contains(" entries=1 dropped=1"),
        "the map in force and what was dropped: {log}"
    );
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join(ALIASES_FILE)).unwrap()).unwrap();
    assert_eq!(
        saved["aliases"].as_array().map(Vec::len),
        Some(1),
        "only what is in force is saved: {saved}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_object_made_since_the_last_scan_is_found_by_one_new_scan() {
    let scanner = live(&["shop-web"]);
    let mut adopted = control(InPlaceSet::new(), scanner.clone(), None);
    // The last scan is old enough to scan again (the interval itself is tested below).
    adopted.rescan_after = Duration::ZERO;
    let web = ("res_web", "container", "shop-web");
    let outcome = adopted
        .replace(&command("adopted.aliases", map(&[web]), Some("p")))
        .await;
    assert_eq!(answer(&outcome)["aliases"], 1);
    assert_eq!(scanner.scans(), 1);
    // A container made after that scan, then adopted: the next map names it.
    scanner.add("shop-new");
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[web, ("res_new", "container", "shop-new")]),
            Some("p"),
        ))
        .await;
    let value = answer(&outcome);
    assert_eq!(value["refused"], json!([]), "found by a new scan: {value}");
    assert_eq!(value["aliases"], 2);
    assert_eq!(scanner.scans(), 2, "one new scan, for the miss");
    // Control: an entry still not there after a new scan is dropped and named.
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[web, ("res_x", "container", "nowhere")]),
            Some("p"),
        ))
        .await;
    let value = answer(&outcome);
    assert_eq!(value["aliases"], 1);
    assert!(
        value["refused"][0]["why"]
            .as_str()
            .unwrap()
            .contains("did not find it"),
        "{value}"
    );
    assert_eq!(scanner.scans(), 3);
}

#[tokio::test]
async fn a_miss_is_scanned_again_at_most_once_per_interval() {
    assert_eq!(RESCAN_AFTER, Duration::from_secs(30), "the interval chosen");
    let scanner = live(&["shop-web"]);
    let mut adopted = control(InPlaceSet::new(), scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    let missing = map(&[
        ("res_web", "container", "shop-web"),
        ("res_x", "container", "nowhere"),
    ]);
    let sent = command("adopted.aliases", missing, Some("p"));
    let elsewhere = |native: &str| {
        command(
            "adopted.aliases",
            map(&[
                ("res_web", "container", "shop-web"),
                ("res_y", "container", native),
            ]),
            Some("p"),
        )
    };
    // The first map scans; a miss right after it is not scanned again, however often, nor is a
    // miss that scan did not look for.
    for _ in 0..3 {
        assert_eq!(answer(&adopted.replace(&sent).await)["aliases"], 1);
    }
    assert_eq!(
        answer(&adopted.replace(&elsewhere("elsewhere")).await)["aliases"],
        1
    );
    assert_eq!(scanner.scans(), 1, "within the interval of the last scan");
    // Once the interval has passed, one miss no scan looked for scans again, and the next ones
    // do not (a miss already looked for scans no more: see the test below).
    age(&adopted, INTERVAL).await;
    for _ in 0..3 {
        assert_eq!(
            answer(&adopted.replace(&elsewhere("elsewhere")).await)["aliases"],
            1
        );
    }
    assert_eq!(
        answer(&adopted.replace(&elsewhere("anywhere")).await)["aliases"],
        1
    );
    assert_eq!(scanner.scans(), 2, "one new scan per interval");
}

/// A map checked against a scan older than the last one (another map scanned meanwhile) is checked
/// against the last one, not left with its older refusals.
#[tokio::test]
async fn a_miss_checked_against_an_older_scan_uses_the_one_another_map_made_since() {
    let scanner = live(&["shop-web"]);
    let mut adopted = control(InPlaceSet::new(), scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    let named: AliasMap = serde_json::from_value(map(&[
        ("res_web", "container", "shop-web"),
        ("res_new", "container", "shop-new"),
    ]))
    .unwrap();
    // Two maps were checked against the same scan, made before a container they name.
    let used = adopted.inventory(&named).await;
    assert_eq!(adopted.refusals(&named, &used).len(), 1);
    age(&adopted, INTERVAL).await;
    scanner.add("shop-new");
    // The first one scans again; the second one, right after, gets that scan.
    let first = adopted.rescan(&used, &named).await.expect("a new scan");
    let second = adopted
        .rescan(&used, &named)
        .await
        .expect("the scan the first map made, newer than the one it used");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(scanner.scans(), 2, "one new scan for both");
    assert!(adopted.refusals(&named, &second).is_empty());
    // Control: a map checked against the last scan, within the interval, gets nothing newer.
    assert!(adopted.rescan(&second, &named).await.is_none());
}

#[tokio::test]
async fn a_scan_with_a_failed_probe_is_never_kept_as_what_this_node_found() {
    let scanner = live(&["shop-web"]);
    scanner.failing.store(true, Ordering::SeqCst);
    let mut adopted = control(InPlaceSet::new(), scanner.clone(), None);
    adopted.rescan_after = Duration::ZERO;
    let web = map(&[("res_web", "container", "shop-web")]);
    for _ in 0..2 {
        let outcome = adopted
            .replace(&command("adopted.aliases", web.clone(), Some("p")))
            .await;
        assert_eq!(answer(&outcome)["aliases"], 1);
    }
    assert_eq!(
        scanner.scans(),
        2,
        "each map was checked against a new scan"
    );
    // What its miss says when a probe did not finish: it may be there all the same.
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[("res_new", "container", "shop-new")]),
            Some("p"),
        ))
        .await;
    let why = answer(&outcome)["refused"][0]["why"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        why.contains("did not find it") && why.contains("engine probe did not finish"),
        "{why}"
    );
    // Control: a scan whose probes all finished is kept for `SCAN_MAX_AGE`.
    scanner.failing.store(false, Ordering::SeqCst);
    let before = scanner.scans();
    for _ in 0..3 {
        let outcome = adopted
            .replace(&command("adopted.aliases", web.clone(), Some("p")))
            .await;
        assert_eq!(answer(&outcome)["aliases"], 1);
    }
    assert_eq!(
        scanner.scans(),
        before + 1,
        "one healthy scan, then kept for the next maps"
    );
}

/// A miss in a scan whose probe did not finish says how soon a new scan looks for it (the rescan
/// interval, up to the longest the back-off reaches), not that the next map checks it again: a map
/// handed over within the interval is checked against the same scan, even when the object is there
/// by then.
#[tokio::test]
async fn a_miss_in_an_unfinished_scan_says_how_soon_a_new_scan_looks_for_it() {
    let scanner = live(&["shop-web"]);
    scanner.failing.store(true, Ordering::SeqCst);
    let adopted = control(InPlaceSet::new(), scanner.clone(), None);
    let new = map(&[("res_new", "container", "shop-new")]);
    let outcome = adopted
        .replace(&command("adopted.aliases", new.clone(), Some("p")))
        .await;
    let why = answer(&outcome)["refused"][0]["why"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        why.contains("engine probe did not finish")
            && why.contains(
                "a new scan looks for it 30 s after that one at the soonest; while the probe \
                 keeps not finishing, each scan waits longer, up to 15 min)"
            ),
        "{why}"
    );
    // The next map, with the container made meanwhile: checked against the same scan.
    scanner.add("shop-new");
    let next = adopted
        .replace(&command("adopted.aliases", new, Some("p")))
        .await;
    assert_eq!(answer(&next)["aliases"], 0, "{next:?}");
    assert_eq!(scanner.scans(), 1, "the same scan");
}

/// A miss in an unfinished scan gives the exact wait before a new scan looks for it, the rescan
/// interval as backed off for that probe's streak ([`super::backed_off`]), not the base interval.
#[tokio::test]
async fn a_miss_in_an_unfinished_scan_gives_the_wait_its_streak_makes() {
    let scanner = live(&["shop-web"]);
    scanner.failing.store(true, Ordering::SeqCst);
    let mut adopted = control(InPlaceSet::new(), scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    let new = map(&[("res_new", "container", "shop-new")]);
    // The third scan in a row (`BACK_OFF_AFTER`) is the first whose wait is backed off.
    assert_eq!(BACK_OFF_AFTER, 3);
    let mut whys = Vec::new();
    for n in 0..3 {
        if n > 0 {
            // Past the interval of the scans before the last one (the base): this map scans.
            age(&adopted, INTERVAL).await;
        }
        let outcome = adopted
            .replace(&command("adopted.aliases", new.clone(), Some("p")))
            .await;
        let why = answer(&outcome)["refused"][0]["why"]
            .as_str()
            .map(str::to_owned);
        whys.push(why.unwrap_or_else(|| panic!("{outcome:?}")));
    }
    assert_eq!(scanner.scans(), 3, "one scan per map: {whys:#?}");
    assert!(
        whys[0].contains("a new scan looks for it 2 min after that one at the soonest"),
        "the first unfinished scan waits the base interval: {}",
        whys[0]
    );
    assert!(
        whys[2].contains("a new scan looks for it 4 min after that one at the soonest"),
        "the third in a row waits twice as long: {}",
        whys[2]
    );
    assert!(
        whys[2].contains("each scan waits longer, up to 15 min"),
        "{}",
        whys[2]
    );
}

/// A miss promises a longer wait only when the probe that did not finish is one the map's kinds
/// need. A service missed while only the engine timed out waits the base interval, scan after scan,
/// so it is promised no back-off; a container missed in the same scan is.
#[tokio::test]
async fn a_miss_promises_a_back_off_only_while_a_probe_its_kind_needs_does_not_finish() {
    let (_containers, _units, set) = containers_and_units();
    let scanner = hung(Duration::ZERO);
    let adopted = control(set, scanner.clone(), None);
    let why = |outcome: &Outcome| {
        answer(outcome)["refused"][0]["why"]
            .as_str()
            .map_or_else(|| panic!("{outcome:?}"), str::to_owned)
    };
    let unit = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[("res_gone", "unit", "gone.service")]),
            Some("p"),
        ))
        .await;
    let unit = why(&unit);
    assert!(
        unit.contains("engine probe did not finish")
            && unit.contains("a new scan looks for it 30 s after that one at the soonest)")
            && !unit.contains("waits longer"),
        "{unit}"
    );
    // Control: the same scan, a container missed: the engine is its probe, so its wait grows.
    let container = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[("res_new", "container", "shop-new")]),
            Some("p"),
        ))
        .await;
    let container = why(&container);
    assert!(
        container.contains("each scan waits longer, up to 15 min"),
        "{container}"
    );
    assert_eq!(scanner.scans(), 1, "both maps are checked against one scan");
}

#[test]
fn a_wait_is_spoken_in_whole_minutes_or_seconds_rounded_up() {
    assert_eq!(super::spoken(Duration::from_secs(30)), "30 s");
    assert_eq!(super::spoken(Duration::from_millis(400)), "1 s");
    assert_eq!(super::spoken(Duration::from_secs(90)), "90 s");
    assert_eq!(super::spoken(Duration::from_mins(15)), "15 min");
    assert_eq!(super::spoken(Duration::ZERO), "0 s");
}

#[tokio::test]
async fn a_hanging_probe_holds_up_no_map_naming_only_what_other_probes_find() {
    let (containers, units, set) = containers_and_units();
    let scanner = hung(Duration::from_millis(10));
    let dir = state_dir("hung-units");
    let mut adopted = control(set, scanner.clone(), Some(dir.clone()));
    adopted.rescan_after = INTERVAL;
    let svc = ("res_svc", "unit", "shop.service");
    // The first map has no scan to be checked against: it waits for one.
    let first = adopted
        .replace(&command("adopted.aliases", map(&[svc]), Some("pln_1")))
        .await;
    assert_eq!(answer(&first)["aliases"], 1);
    assert_eq!(scanner.scans(), 1);
    // More than the interval later, a map naming only services, then an act on one of them.
    age(&adopted, INTERVAL).await;
    let replaced = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[
                svc,
                ("res_worker", "unit", "shop-worker.service"),
                ("res_ssh", "unit", "sshd.service"),
            ]),
            Some("pln_2"),
        ))
        .await;
    let acted = adopted
        .act(
            Verb::Restart,
            &command("adopted.restart", act("res_worker"), Some("pln_2")),
            None,
        )
        .await;
    assert_eq!(
        scanner.scans(),
        1,
        "no new scan was begun (the probe that finds services finished in the kept one), so the \
         map and the act wait for none"
    );
    // Judged from the kept scan: what it found is taken, what the predicate refuses is dropped.
    let value = answer(&replaced);
    assert_eq!(value["aliases"], 2, "{value}");
    assert_eq!(
        value["refused"].as_array().map(Vec::len),
        Some(1),
        "{value}"
    );
    assert_eq!(value["refused"][0]["resource"], "res_ssh", "{value}");
    assert_eq!(code(&acted), "ok", "{acted:?}");
    assert_eq!(units.calls().len(), 1);
    assert_eq!(
        containers.calls(),
        [] as [(String, ever_one_discovery_api::Verb, serde_json::Value); 0]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_hanging_probe_makes_a_map_naming_what_it_finds_scan_once_per_interval() {
    let (_containers, _units, set) = containers_and_units();
    let scanner = hung(Duration::from_millis(10));
    let mut adopted = control(set, scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    let svc = ("res_svc", "unit", "shop.service");
    let web = ("res_web", "container", "shop-web");
    let first = adopted
        .replace(&command("adopted.aliases", map(&[svc]), Some("p")))
        .await;
    assert_eq!(answer(&first)["aliases"], 1);
    assert_eq!(scanner.scans(), 1);
    age(&adopted, INTERVAL).await;
    // A map naming a container: the probe that finds containers did not finish in the kept scan,
    // so the map is checked against one new scan, and no second one for the container that one
    // did not find either (its probe did not finish in it).
    let outcome = adopted
        .replace(&command("adopted.aliases", map(&[svc, web]), Some("p")))
        .await;
    assert_eq!(
        scanner.scans(),
        2,
        "one new scan, so the map waits one scan's time"
    );
    let value = answer(&outcome);
    assert_eq!(value["aliases"], 1, "{value}");
    let why = value["refused"][0]["why"].as_str().unwrap();
    assert!(why.contains("engine probe did not finish"), "{why}");
    // Within the interval, the next maps naming it scan no more.
    for _ in 0..3 {
        let outcome = adopted
            .replace(&command("adopted.aliases", map(&[svc, web]), Some("p")))
            .await;
        assert_eq!(answer(&outcome)["aliases"], 1);
    }
    assert_eq!(scanner.scans(), 2, "at most one scan per interval");
}

/// A probe that does not finish scan after scan is not waited for by every map. From the third such
/// scan in a row, each is reused twice as long as the one before (up to `scan_max_age`); once the
/// probe finishes, the scan is kept as a finished one, and when it hangs again the interval is the
/// rescan interval again.
///
/// The kept scan is made older instead of waiting, and each "not yet" leaves room for a machine
/// that stands still: at least a minute between the age and the interval it stays inside.
#[tokio::test]
async fn a_probe_that_keeps_hanging_is_scanned_for_less_and_less_often() {
    assert_eq!(BACK_OFF_AFTER, 3, "the streak chosen");
    let (_containers, _units, set) = containers_and_units();
    let scanner = hung(Duration::from_millis(10));
    let mut adopted = control(set, scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    adopted.scan_max_age = Duration::from_mins(12);
    let web = command(
        "adopted.aliases",
        map(&[("res_web", "container", "shop-web")]),
        Some("p"),
    );
    let older = |by| age(&adopted, Duration::from_mins(by));
    // The first three scans in a row with the engine probe hung: one per interval, as before.
    for _ in 0..3 {
        assert_eq!(answer(&adopted.replace(&web).await)["aliases"], 0);
        older(3).await;
    }
    assert_eq!(
        scanner.scans(),
        3,
        "one scan per interval while the run is short"
    );
    // From the third, the interval doubles: 4 min after the third scan, 8 min after the fourth.
    adopted.replace(&web).await;
    assert_eq!(scanner.scans(), 3, "3 min after the third scan: not yet");
    older(2).await;
    adopted.replace(&web).await;
    assert_eq!(scanner.scans(), 4, "5 min after the third scan");
    older(6).await;
    adopted.replace(&web).await;
    assert_eq!(scanner.scans(), 4, "6 min after the fourth scan: not yet");
    // The engine answers: the next scan finishes and finds the container.
    scanner.answering.store(true, Ordering::SeqCst);
    older(3).await;
    let found = adopted.replace(&web).await;
    assert_eq!(scanner.scans(), 5, "9 min after the fourth scan");
    assert_eq!(answer(&found)["aliases"], 1, "{found:?}");
    // A finished scan is kept for `scan_max_age`.
    scanner.answering.store(false, Ordering::SeqCst);
    older(10).await;
    adopted.replace(&web).await;
    assert_eq!(scanner.scans(), 5, "a finished scan is kept");
    // It hangs again: the run starts over, so the interval is the rescan interval again.
    older(3).await;
    adopted.replace(&web).await;
    assert_eq!(
        scanner.scans(),
        6,
        "the finished scan is older than `scan_max_age`"
    );
    older(3).await;
    adopted.replace(&web).await;
    assert_eq!(
        scanner.scans(),
        7,
        "one scan per interval again, not the longest wait"
    );
}

/// The interval itself: the rescan interval for the first two scans in a row in which the probe
/// did not finish, then doubled for each one more, never above the age a finished scan is kept.
#[test]
fn the_interval_doubles_from_the_third_unfinished_scan_up_to_the_scan_max_age() {
    let curve: Vec<u64> = (0..=9)
        .map(|streak| super::backed_off(RESCAN_AFTER, streak, SCAN_MAX_AGE).as_secs())
        .collect();
    assert_eq!(curve, [30, 30, 30, 60, 120, 240, 480, 900, 900, 900]);
    assert_eq!(
        super::backed_off(RESCAN_AFTER, u32::MAX, SCAN_MAX_AGE),
        SCAN_MAX_AGE,
        "no overflow"
    );
    // A rescan interval longer than the keep is not shortened.
    assert_eq!(
        super::backed_off(Duration::from_secs(60), 9, Duration::from_secs(10)),
        Duration::from_secs(60)
    );
}

#[tokio::test]
async fn an_entry_this_node_never_finds_does_not_make_every_map_scan() {
    let scanner = live(&["shop-web"]);
    let mut adopted = control(
        InPlaceSet::new().with(Arc::new(Recorder::default())),
        scanner.clone(),
        None,
    );
    // Every map comes after the interval: only what the node already knows holds a scan back.
    adopted.rescan_after = Duration::ZERO;
    let web = ("res_web", "container", "shop-web");
    let sent = command(
        "adopted.aliases",
        map(&[web, ("res_x", "container", "nowhere")]),
        Some("p"),
    );
    for _ in 0..3 {
        let outcome = adopted.replace(&sent).await;
        let value = answer(&outcome);
        assert_eq!(value["aliases"], 1, "{value}");
        assert!(
            value["refused"][0]["why"]
                .as_str()
                .unwrap()
                .contains("did not find it"),
            "{value}"
        );
    }
    assert_eq!(
        scanner.scans(),
        1,
        "the scan made for the first map already looked for it"
    );
    // Control: an entry no scan looked for yet is looked for by one new scan.
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[web, ("res_y", "container", "elsewhere")]),
            Some("p"),
        ))
        .await;
    assert_eq!(answer(&outcome)["aliases"], 1);
    assert_eq!(scanner.scans(), 2);
}

#[tokio::test]
async fn each_mode_offers_only_what_it_allows_on_scans_and_in_its_answers() {
    let recorder = Arc::new(Recorder::default());
    let set = InPlaceSet::new().with(recorder.clone());
    // Control needs a usable state directory for its log (see the test below).
    let dir = state_dir("offers");
    for (mode, verbs) in [
        (Mode::Off, json!({})),
        (Mode::Read, json!({"container": ["status", "logs"]})),
        (
            Mode::Control,
            json!({"container": ["status", "logs", "start", "stop", "restart"]}),
        ),
    ] {
        // On every scan.
        let settings = Settings {
            mode,
            state_dir: Some(dir.clone()),
            ..Settings::default()
        };
        let offered = advertising_under(found(), &set, &settings, signed)
            .scan(&ScanRequest::default())
            .await
            .in_place
            .unwrap();
        assert_eq!(offered.allows, mode.as_str());
        assert_eq!(json!(offered.verbs), verbs, "{mode:?}");
        assert!(!offered.unlogged, "{mode:?}: it has its state directory");
        // In its answer to a map (off has no `adopted.aliases` at all).
        if mode == Mode::Off {
            continue;
        }
        let adopted = signed_by(
            Adopted::new(set.clone(), found(), Some(dir.clone()), mode),
            signed,
        );
        let outcome = adopted
            .replace(&command(
                "adopted.aliases",
                map(&[("res_web", "container", "shop-web")]),
                Some("p"),
            ))
            .await;
        let value = answer(&outcome);
        assert_eq!(value["allows"], mode.as_str());
        assert_eq!(value["verbs"], verbs, "{mode:?}");
        assert_eq!(value.get("unlogged"), None, "{mode:?}: said only when true");
    }
    assert!(recorder.calls().is_empty(), "offering acts on nothing");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Control without a usable state directory offers only reading, on scans and in its answers (every
/// change would be refused); `allows` still says control. Both also say why (`unlogged`), so the
/// platform names the state directory; with one, neither says it.
#[tokio::test]
async fn control_without_a_usable_state_directory_offers_only_reading() {
    let set = InPlaceSet::new().with(Arc::new(Recorder::default()));
    let read = json!({"container": ["status", "logs"]});
    let missing = std::env::temp_dir().join(format!(
        "ever-one-agent-adopted-not-there-{}",
        std::process::id()
    ));
    for state_dir in [None, Some(missing)] {
        let settings = Settings {
            mode: Mode::Control,
            state_dir: state_dir.clone(),
            ..Settings::default()
        };
        let offered = advertising_under(found(), &set, &settings, signed)
            .scan(&ScanRequest::default())
            .await
            .in_place
            .unwrap();
        assert_eq!(offered.allows, "control");
        assert_eq!(json!(offered.verbs), read, "{state_dir:?}");
        assert!(offered.unlogged, "{state_dir:?}: the scan says why");
        let adopted = control(set.clone(), found(), state_dir.clone());
        let outcome = adopted
            .replace(&command(
                "adopted.aliases",
                map(&[("res_web", "container", "shop-web")]),
                Some("p"),
            ))
            .await;
        let value = answer(&outcome);
        assert_eq!(value["allows"], "control");
        assert_eq!(value["verbs"], read, "{state_dir:?}");
        assert_eq!(
            value["unlogged"], true,
            "{state_dir:?}: the answer says why"
        );
    }
    // Control: with one, control offers what changes what runs, on both.
    let dir = state_dir("offers-control");
    let all = json!({"container": ["status", "logs", "start", "stop", "restart"]});
    let settings = Settings {
        mode: Mode::Control,
        state_dir: Some(dir.clone()),
        ..Settings::default()
    };
    let offered = advertising_under(found(), &set, &settings, signed)
        .scan(&ScanRequest::default())
        .await
        .in_place
        .unwrap();
    assert_eq!(json!(offered.verbs), all);
    assert!(!offered.unlogged);
    let adopted = control(set, found(), Some(dir.clone()));
    let outcome = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[("res_web", "container", "shop-web")]),
            Some("p"),
        ))
        .await;
    assert_eq!(answer(&outcome)["verbs"], all);
    assert_eq!(answer(&outcome).get("unlogged"), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_old_scan_is_made_again_before_a_map_is_checked() {
    let scanner = found();
    let mut adopted = control(InPlaceSet::new(), scanner.clone(), None);
    adopted.scan_max_age = Duration::ZERO;
    for _ in 0..2 {
        let outcome = adopted
            .replace(&command(
                "adopted.aliases",
                map(&[("res_web", "container", "shop-web")]),
                Some("p"),
            ))
            .await;
        assert_eq!(code(&outcome), "ok");
    }
    assert_eq!(scanner.scans.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_object_that_was_not_adopted_is_refused_and_nothing_is_called() {
    let dir = state_dir("not-adopted");
    let recorder = Arc::new(Recorder::default());
    let adopted = agent(&recorder, Some(dir.clone())).await;
    for verb in [Verb::Status, Verb::Logs, Verb::Stop, Verb::Restart] {
        let outcome = adopted
            .act(
                verb,
                &command(&verb.command(), act("res_other"), Some("pln_1")),
                None,
            )
            .await;
        assert_eq!(code(&outcome), "forbidden", "{verb:?}");
        assert_eq!(message(&outcome), "this object was not adopted");
    }
    assert!(recorder.calls().is_empty(), "{:?}", recorder.calls());
    // Known-good control: the adopted one is acted on, once, by its own name.
    let outcome = adopted
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(
        outcome,
        Outcome::Ok {
            value: json!({"state": "running", "verb": "stop"})
        }
    );
    assert_eq!(
        recorder.calls(),
        vec![("shop-web".to_owned(), Verb::Stop, Value::Null)]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_changing_verb_needs_the_plan_id_and_a_reading_one_does_not() {
    let dir = state_dir("plan");
    let recorder = Arc::new(Recorder::default());
    let adopted = agent(&recorder, Some(dir.clone())).await;
    for plan in [None, Some(""), Some("  ")] {
        for verb in [Verb::Start, Verb::Stop, Verb::Restart] {
            let outcome = adopted
                .act(verb, &command(&verb.command(), act("res_web"), plan), None)
                .await;
            assert_eq!(code(&outcome), "forbidden", "{verb:?} {plan:?}");
        }
    }
    assert_eq!(
        recorder.calls(),
        [] as [(String, ever_one_discovery_api::Verb, serde_json::Value); 0]
    );
    // Control: with the plan id it is done.
    let outcome = adopted
        .act(
            Verb::Restart,
            &command("adopted.restart", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "ok");
    // Reading needs no plan; arguments reach the provider as they were sent.
    let outcome = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "ok");
    let logs = json!({"resource": "res_web", "args": {"lines": 50}});
    assert_eq!(
        code(
            &adopted
                .act(Verb::Logs, &command("adopted.logs", logs, None), None)
                .await
        ),
        "ok"
    );
    let calls = recorder.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[2],
        ("shop-web".into(), Verb::Logs, json!({"lines": 50}))
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn no_change_is_made_without_its_line_in_the_actions_log() {
    let recorder = Arc::new(Recorder::default());
    // No state directory: a change is refused, and nothing is called.
    let adopted = agent(&recorder, None).await;
    let outcome = adopted
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "forbidden");
    assert!(message(&outcome).contains("actions log"));
    assert_eq!(
        recorder.calls(),
        [] as [(String, ever_one_discovery_api::Verb, serde_json::Value); 0]
    );
    // Reading needs no log (control).
    let outcome = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "ok");
    assert_eq!(recorder.calls().len(), 1);
    // The log cannot be written (its place is taken by a directory): refused, nothing called.
    let dir = state_dir("unwritable");
    let recorder = Arc::new(Recorder::default());
    let adopted = control(
        InPlaceSet::new().with(recorder.clone()),
        found(),
        Some(dir.clone()),
    );
    *adopted.aliases.write().unwrap() = Arc::new(Kept {
        map: serde_json::from_value(map(&[("res_web", "container", "shop-web")])).unwrap(),
        signed_under: signed(),
    });
    std::fs::create_dir_all(dir.join(ACTIONS_LOG)).unwrap();
    let outcome = adopted
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "failed");
    assert_eq!(
        recorder.calls(),
        [] as [(String, ever_one_discovery_api::Verb, serde_json::Value); 0]
    );
    // Control: once the log can be written, the change is made.
    std::fs::remove_dir_all(dir.join(ACTIONS_LOG)).unwrap();
    let outcome = adopted
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "ok");
    assert_eq!(recorder.calls().len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_change_cut_off_at_its_expiry_still_gets_its_closing_line() {
    let dir = state_dir("expiry");
    let recorder = Arc::new(Recorder {
        hanging: true,
        ..Recorder::default()
    });
    let adopted = agent(&recorder, Some(dir.clone())).await;
    let stop = command("adopted.stop", act("res_web"), Some("pln_1"));
    // The runtime drops the handler at the command's expiry; here, once its provider is at work on
    // it (it never answers), with the deadline passed.
    let begun = |n: usize| {
        let recorder = recorder.clone();
        async move {
            while recorder.calls().len() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    tokio::select! {
        answered = adopted.act(Verb::Stop, &stop, Some(Instant::now())) => {
            panic!("the act answered: {answered:?}")
        }
        () = begun(1) => {}
    }
    let log = log_of(&dir);
    let last: Vec<&str> = log.lines().rev().take(2).collect();
    assert!(last[1].contains(" started verb=stop "), "{log}");
    assert!(
        last[0].contains(" failed verb=stop resource=res_web kind=container native=shop-web ")
            && last[0].contains(" code=expired"),
        "{log}"
    );
    // Without a deadline the drop is an interruption.
    tokio::select! {
        answered = adopted.act(Verb::Stop, &stop, None) => {
            panic!("the act answered: {answered:?}")
        }
        () = begun(2) => {}
    }
    assert!(
        log_of(&dir)
            .lines()
            .last()
            .unwrap()
            .ends_with(" code=interrupted")
    );
    // Known-good control: an act that answers has one closing line, its own.
    let dir2 = state_dir("expiry-control");
    let quick = Arc::new(Recorder::default());
    let adopted = agent(&quick, Some(dir2.clone())).await;
    let outcome = adopted.act(Verb::Stop, &stop, None).await;
    assert_eq!(code(&outcome), "ok");
    let log = log_of(&dir2);
    assert!(!log.contains("code=interrupted") && !log.contains("code=expired"));
    assert_eq!(log.lines().filter(|l| l.contains(" verb=stop ")).count(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&dir2).unwrap();
}

#[tokio::test]
async fn kinds_without_a_provider_verbs_it_does_not_list_and_bad_payloads_are_refused() {
    let dir = state_dir("unsupported");
    let recorder = Arc::new(Recorder::default());
    let adopted = agent(&recorder, Some(dir.clone())).await;
    // `res_svc` is a unit: no provider here.
    let outcome = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_svc"), None),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "unsupported");
    // The recorder does not list reload.
    let outcome = adopted
        .act(
            Verb::Reload,
            &command("adopted.reload", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "unsupported");
    for payload in [Value::Null, json!({"resource": 7}), json!("res_web")] {
        let outcome = adopted
            .act(
                Verb::Status,
                &command("adopted.status", payload.clone(), None),
                None,
            )
            .await;
        assert_eq!(code(&outcome), "invalid", "{payload}");
    }
    assert_eq!(
        recorder.calls(),
        [] as [(String, ever_one_discovery_api::Verb, serde_json::Value); 0]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_failure_keeps_its_code_and_its_tail() {
    let dir = state_dir("failure");
    let recorder = Arc::new(Recorder {
        failing: true,
        ..Recorder::default()
    });
    let adopted = agent(&recorder, Some(dir.clone())).await;
    let outcome = adopted
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "failed");
    assert_eq!(
        message(&outcome),
        "the engine answered 500\nshop-web: could not stop"
    );
    assert!(
        log_of(&dir)
            .lines()
            .last()
            .unwrap()
            .ends_with(" code=failed")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn the_alias_map_is_replaced_whole_and_only_with_a_plan() {
    let recorder = Arc::new(Recorder::default());
    // Control offers what changes what runs only with a usable state directory
    // (`control_without_a_usable_state_directory_offers_only_reading`).
    let dir = state_dir("replaced");
    let adopted = agent(&recorder, Some(dir.clone())).await;
    let next = map(&[("res_api", "container", "shop-api")]);
    // Without a plan: refused, and the old map stands.
    for plan in [None, Some(" ")] {
        let outcome = adopted
            .replace(&command("adopted.aliases", next.clone(), plan))
            .await;
        assert_eq!(code(&outcome), "forbidden");
    }
    // A malformed map: refused whole.
    let twice = map(&[
        ("res_api", "container", "shop-api"),
        ("res_api", "container", "shop-web"),
    ]);
    let outcome = adopted
        .replace(&command("adopted.aliases", twice, Some("pln_2")))
        .await;
    assert_eq!(code(&outcome), "invalid");
    let outcome = adopted
        .replace(&command("adopted.aliases", Value::Null, Some("pln_2")))
        .await;
    assert_eq!(code(&outcome), "invalid");
    assert!(adopted.aliases().map.lookup("res_web").is_some());
    assert!(adopted.aliases().map.lookup("res_api").is_none());
    // With a plan it replaces everything, and says what this node can do per kind.
    let outcome = adopted
        .replace(&command("adopted.aliases", next, Some("pln_2")))
        .await;
    assert_eq!(
        outcome,
        Outcome::Ok {
            value: json!({
                "aliases": 1,
                "refused": [],
                "allows": "control",
                "verbs": {"container": ["status", "logs", "start", "stop", "restart"]}
            })
        }
    );
    assert!(adopted.aliases().map.lookup("res_web").is_none());
    let outcome = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "forbidden", "a removed entry is refused");
    let outcome = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_api"), None),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "ok");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn the_alias_map_survives_a_restart_in_the_state_directory() {
    let dir = state_dir("restart");
    let recorder = Arc::new(Recorder::default());
    let _first = agent(&recorder, Some(dir.clone())).await;
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join(ALIASES_FILE)).unwrap()).unwrap();
    assert_eq!(saved["aliases"][0]["native"], "shop-web");
    // A new agent on the same directory acts on the saved map without being sent it.
    let again = control(
        InPlaceSet::new().with(recorder.clone()),
        found(),
        Some(dir.clone()),
    );
    let outcome = again
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_web"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&outcome), "ok");
    // Control: without the directory nothing is remembered.
    let forgetful = control(InPlaceSet::new().with(recorder.clone()), found(), None);
    assert!(forgetful.aliases().map.is_empty());
    // A damaged file is not trusted: the node starts with an empty map.
    std::fs::write(
        dir.join(ALIASES_FILE),
        b"{\"aliases\": [{\"resource\": 1}]}",
    )
    .unwrap();
    let damaged = control(
        InPlaceSet::new().with(recorder.clone()),
        found(),
        Some(dir.clone()),
    );
    assert!(damaged.aliases().map.is_empty());
    // A directory that does not exist is no directory.
    let missing = control(InPlaceSet::new(), found(), Some(dir.join("nope")));
    assert!(missing.dir().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn every_change_is_logged_before_and_after_and_never_its_payload() {
    let dir = state_dir("audit");
    let recorder = Arc::new(Recorder::default());
    let adopted = agent(&recorder, Some(dir.clone())).await;
    let secret = json!({"resource": "res_web", "args": {"note": "args-sentinel-9f2"}});
    let ok = adopted
        .act(
            Verb::Restart,
            &command("adopted.restart", secret, Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&ok), "ok");
    // Reading is not logged.
    let _ = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    // A refusal is one line.
    let refused = adopted
        .act(
            Verb::Stop,
            &command("adopted.stop", act("res_other"), Some("pln_1")),
            None,
        )
        .await;
    assert_eq!(code(&refused), "forbidden");
    let refused = adopted
        .replace(&command("adopted.aliases", map(&[]), None))
        .await;
    assert_eq!(code(&refused), "forbidden");
    let log = log_of(&dir);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 6, "{log}");
    let phases: Vec<&str> = lines
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap())
        .collect();
    assert_eq!(
        phases,
        vec!["started", "ok", "started", "ok", "refused", "refused"]
    );
    assert!(lines[0].contains(" verb=aliases ") && lines[0].contains(" entries=2"));
    assert!(lines[2].contains(
        " verb=restart resource=res_web kind=container native=shop-web principal=acc_jane plan=pln_1"
    ));
    assert!(lines[3].contains(" duration_ms="));
    assert!(lines[4].contains(" verb=stop resource=res_other kind=- native=- "));
    assert!(lines[4].ends_with(" code=forbidden"));
    assert!(lines[5].contains(" verb=aliases ") && lines[5].contains(" plan=- "));
    // No payload in the log: the sentinel is absent, the resource it came with is present.
    assert!(!log.contains("args-sentinel-9f2") && log.contains("res_web"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_audit_line_is_one_line_of_safe_values() {
    let line = AuditLine {
        at_ms: 1_763_028_000_123,
        phase: Phase::Failed,
        verb: "stop",
        resource: Some("res_1"),
        kind: Some("container"),
        native: Some("shop-web"),
        principal: Some("Jane Doe\nfake 2026 ok"),
        plan: Some("https://u:pw@plans/1"),
        entries: None,
        dropped: None,
        duration_ms: Some(812),
        code: Some("failed"),
    };
    let text = audit_line(&line);
    assert_eq!(
        text,
        "2025-11-13T10:00:00.123Z failed verb=stop resource=res_1 kind=container native=shop-web \
         principal=\"Jane Doe\\nfake 2026 ok\" plan=https://***@plans/1 duration_ms=812 code=failed"
    );
    assert_eq!(text.lines().count(), 1);
    let bare = audit_line(&AuditLine {
        at_ms: 0,
        ..AuditLine::new(Phase::Refused, "aliases")
    });
    assert_eq!(
        bare,
        "1970-01-01T00:00:00.000Z refused verb=aliases resource=- kind=- native=- principal=- plan=-"
    );
    let long = "x".repeat(400);
    let clipped = audit_line(&AuditLine {
        native: Some(&long),
        ..AuditLine::new(Phase::Ok, "start")
    });
    assert!(clipped.contains(&format!("native={} ", "x".repeat(255))));
}

#[test]
fn separators_and_direction_overrides_are_escaped_not_written() {
    for (sneaky, escaped) in [
        ("acc\u{2028}fake", "\\u2028"),
        ("acc\u{2029}fake", "\\u2029"),
        ("acc\u{85}fake", "\\u0085"),
        ("acc\u{202E}kaf", "\\u202e"),
        ("acc\u{2066}x", "\\u2066"),
        ("acc\u{7}bell", "\\u0007"),
    ] {
        let text = audit_line(&AuditLine {
            principal: Some(sneaky),
            ..AuditLine::new(Phase::Started, "stop")
        });
        assert!(
            text.contains(&format!("principal=\"acc{escaped}")),
            "{text}"
        );
        assert!(
            !text.chars().any(|c| c == sneaky.chars().nth(3).unwrap()),
            "{sneaky:?} is not written as it is"
        );
    }
    // Known-good control: a plain value is written as it is, unquoted.
    let plain = audit_line(&AuditLine {
        principal: Some("acc_jane"),
        ..AuditLine::new(Phase::Started, "stop")
    });
    assert!(plain.contains(" principal=acc_jane "));
}

#[test]
fn times_are_rfc3339_in_utc() {
    assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
    assert_eq!(rfc3339(1_700_000_000_000), "2023-11-14T22:13:20.000Z");
    assert_eq!(rfc3339(4_107_542_399_999), "2100-02-28T23:59:59.999Z");
    assert_eq!(rfc3339(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
}

#[tokio::test]
async fn the_handler_objects_share_one_map() {
    let dir = state_dir("shared");
    let recorder = Arc::new(Recorder::default());
    let shared = Arc::new(control(
        InPlaceSet::new().with(recorder.clone()),
        found(),
        Some(dir.clone()),
    ));
    let replace = Replace(shared.clone());
    let stop = Act(shared, Verb::Stop);
    assert_eq!(
        code(
            &stop
                .handle(&command("adopted.stop", act("res_web"), Some("p")))
                .await
        ),
        "forbidden"
    );
    let replaced = replace
        .handle(&command(
            "adopted.aliases",
            map(&[("res_web", "container", "shop-web")]),
            Some("p"),
        ))
        .await;
    assert_eq!(code(&replaced), "ok");
    assert_eq!(
        code(
            &stop
                .handle(&command("adopted.stop", act("res_web"), Some("p")))
                .await
        ),
        "ok"
    );
    assert_eq!(recorder.calls().len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An engine a test takes down and brings back: while it is down nothing answers on its API (it
/// restarts, it is being upgraded), though its socket is there. Up, it runs one container,
/// `shop-web`.
struct Restarting {
    up: AtomicBool,
}

#[async_trait]
impl ever_one_probe_engine::EngineApi for Restarting {
    async fn get(&self, path: &str) -> Option<Value> {
        if !self.up.load(Ordering::SeqCst) {
            return None;
        }
        match path {
            "/version" => Some(json!({ "Version": "28.0.0" })),
            "/containers/json?all=1" => Some(json!([{
                "Id": "c0ffee",
                "Names": ["/shop-web"],
                "Image": "shop-web:1",
                "State": "running",
            }])),
            _ => None,
        }
    }
}

/// A scanner that counts the scans of the one it wraps.
struct Counted<S> {
    inner: S,
    scans: AtomicUsize,
}

impl<S> Counted<S> {
    fn scans(&self) -> usize {
        self.scans.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl<S: Scanner> Scanner for Counted<S> {
    fn probes(&self) -> Vec<String> {
        self.inner.probes()
    }

    async fn scan(&self, request: &ScanRequest) -> Inventory {
        self.scans.fetch_add(1, Ordering::SeqCst);
        self.inner.scan(request).await
    }
}

/// The node's own scan runner with only the real engine probe, `probe`, on a host at `.`.
fn engine_scanner(
    probe: ever_one_probe_engine::EngineProbe,
    host: ever_one_discovery_api::Host,
) -> Arc<Counted<ever_one_discovery_scan::StandardScanner>> {
    let set = ever_one_discovery_api::ProbeSet::new().with(Arc::new(probe));
    Arc::new(Counted {
        inner: ever_one_discovery_scan::StandardScanner::new(set, host),
        scans: AtomicUsize::new(0),
    })
}

/// An engine that is there but does not answer for a moment (a restart) leaves no scan that hides
/// its containers past the rescan interval. Through the real engine probe and scan runner: the map
/// checked while the engine restarts drops the container; once the engine answers, the next map
/// after the rescan interval finds it (not 15 minutes later).
#[tokio::test]
async fn an_engine_that_did_not_answer_for_a_moment_hides_its_containers_no_longer_than_the_interval()
 {
    let engine = Arc::new(Restarting {
        up: AtomicBool::new(false),
    });
    let scanner = engine_scanner(
        ever_one_probe_engine::EngineProbe::with_api(engine.clone()),
        ever_one_discovery_api::Host::at("."),
    );
    let (containers, _units, providers) = containers_and_units();
    let mut adopted = control(providers, scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    let sent = command(
        "adopted.aliases",
        map(&[("res_web", "container", "shop-web")]),
        Some("p"),
    );
    // The engine restarts while the map is checked: the container is not found.
    let outcome = adopted.replace(&sent).await;
    let value = answer(&outcome);
    assert_eq!(value["aliases"], 0, "{value}");
    assert_eq!(value["refused"][0]["resource"], "res_web", "{value}");
    // The engine answers again; after the rescan interval the next map finds the container.
    engine.up.store(true, Ordering::SeqCst);
    age(&adopted, INTERVAL).await;
    let outcome = adopted.replace(&sent).await;
    let value = answer(&outcome);
    assert_eq!(
        (value["aliases"].clone(), value["refused"].clone()),
        (json!(1), json!([])),
        "the container is found once the engine answers: {value} ({} scans)",
        scanner.scans()
    );
    let acted = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    assert_eq!(code(&acted), "ok", "{acted:?}");
    assert_eq!(containers.calls().len(), 1);
}

/// An engine that owns its socket: a test removes the socket while the engine restarts and puts
/// it back. Its API answers with the containers `names` (it is read only while the socket is
/// there).
struct OwnSocket {
    names: Mutex<Vec<String>>,
}

#[async_trait]
impl ever_one_probe_engine::EngineApi for OwnSocket {
    async fn get(&self, path: &str) -> Option<Value> {
        match path {
            "/version" => Some(json!({ "Version": "28.0.0" })),
            "/containers/json?all=1" => Some(Value::Array(
                self.names
                    .lock()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        json!({
                            "Id": format!("c0ffee{i}"),
                            "Names": [format!("/{name}")],
                            "Image": "shop:1",
                            "State": "running",
                        })
                    })
                    .collect(),
            )),
            _ => None,
        }
    }
}

/// An engine that removes its socket while it restarts must not look like no engine at all: a
/// container made as it came back would stay refused for minutes (the scan that missed it would
/// count as finished, and its miss would be remembered). Through the real engine probe and scan
/// runner: the scan made while the socket is gone counts as the engine not answering, so the next
/// map after the rescan interval scans again and finds the container.
#[tokio::test]
async fn an_engine_that_removes_its_socket_while_it_restarts_hides_a_container_no_longer_than_the_interval()
 {
    let socket = std::env::temp_dir().join(format!(
        "ever-one-agent-own-socket-{}.sock",
        std::process::id()
    ));
    std::fs::write(&socket, b"").unwrap();
    let engine = Arc::new(OwnSocket {
        names: Mutex::new(vec!["shop-web".to_owned()]),
    });
    let scanner = engine_scanner(
        ever_one_probe_engine::EngineProbe::with_api_behind_socket(engine.clone()),
        ever_one_discovery_api::Host::at(".").with_engine(&socket),
    );
    let (_containers, _units, providers) = containers_and_units();
    let mut adopted = control(providers, scanner.clone(), None);
    adopted.rescan_after = INTERVAL;
    let web = ("res_web", "container", "shop-web");
    let new = ("res_new", "container", "shop-new");
    let first = adopted
        .replace(&command("adopted.aliases", map(&[web]), Some("p")))
        .await;
    assert_eq!(answer(&first)["aliases"], 1, "{first:?}");
    // The engine restarts and removes its socket; a map naming a container made meanwhile scans
    // again (a miss) and finds neither.
    std::fs::remove_file(&socket).unwrap();
    age(&adopted, INTERVAL).await;
    let both = command("adopted.aliases", map(&[web, new]), Some("p"));
    let during = adopted.replace(&both).await;
    assert_eq!(answer(&during)["aliases"], 0, "{during:?}");
    assert_eq!(scanner.scans(), 2);
    // It is back with the new container: the next map after the interval finds both.
    engine.names.lock().unwrap().push("shop-new".to_owned());
    std::fs::write(&socket, b"").unwrap();
    age(&adopted, INTERVAL).await;
    let after = adopted.replace(&both).await;
    let _ = std::fs::remove_file(&socket);
    let value = answer(&after);
    assert_eq!(
        (value["aliases"].clone(), value["refused"].clone()),
        (json!(2), json!([])),
        "found once the engine is back: {value} ({} scans)",
        scanner.scans()
    );
}

/// The control: on a node with no container engine at all (its socket is not there), a scan finds
/// no container and that is what the node has, so maps naming a container do not each make a new
/// scan.
#[tokio::test]
async fn a_node_without_a_container_engine_does_not_scan_again_for_every_map_naming_a_container() {
    let missing = std::env::temp_dir().join(format!(
        "ever-one-agent-no-engine-{}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&missing);
    let scanner = engine_scanner(
        ever_one_probe_engine::EngineProbe::new(),
        ever_one_discovery_api::Host::at(".").with_engine(missing),
    );
    let (_containers, _units, providers) = containers_and_units();
    let mut adopted = control(providers, scanner.clone(), None);
    // Every map comes after the rescan interval.
    adopted.rescan_after = Duration::ZERO;
    let sent = command(
        "adopted.aliases",
        map(&[("res_web", "container", "shop-web")]),
        Some("p"),
    );
    for _ in 0..3 {
        let outcome = adopted.replace(&sent).await;
        let value = answer(&outcome);
        assert_eq!(value["aliases"], 0, "{value}");
        assert_eq!(value["refused"][0]["resource"], "res_web", "{value}");
    }
    assert_eq!(
        scanner.scans(),
        1,
        "no engine here: the first scan already looked for the container"
    );
}

/// A container removed and made again under its name while a scan ran is missing from that scan,
/// which looked for it. The miss is remembered only for a few minutes (`look_again_after`), not for
/// as long as the scan is kept: the first map after that looks again with one new scan and finds
/// it.
#[tokio::test]
async fn a_container_made_again_after_a_scan_that_missed_it_is_found_within_minutes() {
    // `shop-web` is being made again while the first scan runs.
    let scanner = live(&["shop-api"]);
    let (containers, _units, providers) = containers_and_units();
    let mut adopted = control(providers, scanner.clone(), None);
    adopted.rescan_after = Duration::ZERO;
    let window = adopted.look_again_after;
    let sent = command(
        "adopted.aliases",
        map(&[("res_web", "container", "shop-web")]),
        Some("p"),
    );
    let outcome = adopted.replace(&sent).await;
    assert_eq!(answer(&outcome)["aliases"], 0, "{outcome:?}");
    scanner.add("shop-web");
    // Meanwhile the miss is remembered: no scan for every map.
    let outcome = adopted.replace(&sent).await;
    assert_eq!(answer(&outcome)["aliases"], 0, "{outcome:?}");
    assert_eq!(scanner.scans(), 1, "the miss is remembered for a while");
    // Then one more look, once the window is over, finds it.
    age(&adopted, window).await;
    let outcome = adopted.replace(&sent).await;
    let value = answer(&outcome);
    assert_eq!(
        (value["aliases"].clone(), value["refused"].clone()),
        (json!(1), json!([])),
        "{value} ({} scans)",
        scanner.scans()
    );
    assert_eq!(scanner.scans(), 2, "one more scan");
    let acted = adopted
        .act(
            Verb::Status,
            &command("adopted.status", act("res_web"), None),
            None,
        )
        .await;
    assert_eq!(code(&acted), "ok", "{acted:?}");
    assert_eq!(containers.calls().len(), 1);
}

/// Only `ok` and `skipped` count as a probe that ran to its end (the match in `finished` names
/// every status, so a status added later is placed there before the agent builds).
#[test]
fn only_a_probe_that_ran_or_had_nothing_here_to_read_finished() {
    assert!(super::finished(ProbeStatus::Ok));
    assert!(super::finished(ProbeStatus::Skipped));
    assert!(!super::finished(ProbeStatus::Failed));
    assert!(!super::finished(ProbeStatus::TimedOut));
}

/// Spec 025 decision 14 (the signed-plan follow-up): while the node has pinned no key of its
/// Ever One, it takes no alias map and offers nothing, and its answer and every scan say why
/// (`unsigned`); every verb is refused before any provider is called.
#[tokio::test]
async fn a_node_that_pinned_no_key_takes_no_map_and_acts_on_nothing() {
    let dir = state_dir("unpinned");
    let recorder = Arc::new(Recorder::default());
    let set = InPlaceSet::new().with(recorder.clone());
    for mode in [Mode::Read, Mode::Control] {
        let adopted = signed_by(
            Adopted::new(set.clone(), found(), Some(dir.clone()), mode),
            unpinned,
        );
        let outcome = adopted
            .replace(&command(
                "adopted.aliases",
                map(&[("res_web", "container", "shop-web")]),
                Some("pln_1"),
            ))
            .await;
        let value = answer(&outcome);
        assert_eq!(value["aliases"], 0, "{mode:?}");
        assert_eq!(value["verbs"], json!({}), "{mode:?}: nothing is offered");
        assert_eq!(value["unsigned"], true, "{mode:?}: the answer says why");
        assert_eq!(value["allows"], mode.as_str());
        assert!(
            adopted.aliases().map.is_empty(),
            "{mode:?}: the map is not taken"
        );
        assert!(!dir.join(ALIASES_FILE).exists(), "{mode:?}: nor saved");
        for (verb, name) in [
            (Verb::Status, "adopted.status"),
            (Verb::Stop, "adopted.stop"),
        ] {
            let outcome = adopted
                .act(verb, &command(name, act("res_web"), Some("pln_1")), None)
                .await;
            assert_eq!(code(&outcome), "forbidden", "{mode:?} {name}");
            assert!(
                message(&outcome).contains("no certificate from Ever One"),
                "{mode:?} {name}: {}",
                message(&outcome)
            );
        }
        // Every scan says the same: outside a command the runtime says nothing was verified.
        let settings = Settings {
            mode,
            state_dir: Some(dir.clone()),
            ..Settings::default()
        };
        let offered = advertising(found(), &set, &settings)
            .scan(&ScanRequest::default())
            .await
            .in_place
            .unwrap();
        assert_eq!(json!(offered.verbs), json!({}), "{mode:?}");
        assert!(offered.unsigned, "{mode:?}: the scan says why");
    }
    assert!(recorder.calls().is_empty(), "no provider is called");
    // Off offers nothing and has nothing to say why.
    let off = advertising(
        found(),
        &set,
        &Settings {
            state_dir: Some(dir.clone()),
            ..Settings::default()
        },
    )
    .scan(&ScanRequest::default())
    .await
    .in_place
    .unwrap();
    assert!(!off.unsigned);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Spec 025 decision 14: a map is in force only under the key and for the node its command was
/// verified under, in memory and after a restart. Once the node enrolls again or One's key
/// changes, every verb on the kept map is refused before any provider is called, until Ever One
/// sends the map again (as it does before each act).
#[tokio::test]
async fn a_map_is_in_force_only_under_the_key_it_came_with() {
    let dir = state_dir("signed-under");
    let recorder = Arc::new(Recorder::default());
    let mut adopted = agent(&recorder, Some(dir.clone())).await;
    let stop = || command("adopted.stop", act("res_web"), Some("pln_1"));
    let status = || command("adopted.status", act("res_web"), None);
    assert_eq!(code(&adopted.act(Verb::Stop, &stop(), None).await), "ok");
    let saved: Value =
        serde_json::from_slice(&std::fs::read(dir.join(ALIASES_FILE)).unwrap()).unwrap();
    assert_eq!(
        saved["signed_under"], SIGNER,
        "kept with what it was verified under"
    );
    adopted.signed_under = other_key;
    let restarted = signed_by(
        Adopted::new(
            InPlaceSet::new().with(recorder.clone()),
            found(),
            Some(dir.clone()),
            Mode::Control,
        ),
        other_key,
    );
    for node in [&adopted, &restarted] {
        let outcome = node.act(Verb::Stop, &stop(), None).await;
        assert_eq!(code(&outcome), "forbidden");
        assert!(
            message(&outcome).contains("not sent under the key"),
            "{}",
            message(&outcome)
        );
        let outcome = node.act(Verb::Status, &status(), None).await;
        assert_eq!(code(&outcome), "forbidden", "reading too");
    }
    // The control: the restarted node under the key the map came with acts on it.
    let same = signed_by(
        Adopted::new(
            InPlaceSet::new().with(recorder.clone()),
            found(),
            Some(dir.clone()),
            Mode::Control,
        ),
        signed,
    );
    assert_eq!(code(&same.act(Verb::Status, &status(), None).await), "ok");
    assert_eq!(
        recorder.calls().len(),
        2,
        "no provider is called when refused"
    );
    // Sent again under the new key, it is in force again.
    let replaced = adopted
        .replace(&command(
            "adopted.aliases",
            map(&[("res_web", "container", "shop-web")]),
            Some("pln_2"),
        ))
        .await;
    assert_eq!(answer(&replaced)["aliases"], 1);
    assert_eq!(code(&adopted.act(Verb::Stop, &stop(), None).await), "ok");
    assert_eq!(recorder.calls().len(), 3);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Spec 025 decision 14: a map an older agent kept (its file has no `signed_under`) was never
/// checked against a pinned key, so nothing in it is in force until Ever One sends it again.
#[tokio::test]
async fn a_map_kept_before_the_node_checked_it_is_not_in_force() {
    let dir = state_dir("kept-unchecked");
    let recorder = Arc::new(Recorder::default());
    let old = map(&[("res_web", "container", "shop-web")]);
    ever_one_adopted::files::write_private(
        &dir.join(ALIASES_FILE),
        &serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    let adopted = control(
        InPlaceSet::new().with(recorder.clone()),
        found(),
        Some(dir.clone()),
    );
    assert!(
        adopted.aliases().map.lookup("res_web").is_some(),
        "the file is read"
    );
    let stop = || command("adopted.stop", act("res_web"), Some("pln_1"));
    let outcome = adopted.act(Verb::Stop, &stop(), None).await;
    assert_eq!(code(&outcome), "forbidden");
    assert!(
        message(&outcome).contains("not sent under the key"),
        "{}",
        message(&outcome)
    );
    assert!(recorder.calls().is_empty(), "no provider is called");
    let replaced = adopted
        .replace(&command("adopted.aliases", old, Some("pln_1")))
        .await;
    assert_eq!(answer(&replaced)["aliases"], 1);
    assert_eq!(code(&adopted.act(Verb::Stop, &stop(), None).await), "ok");
    std::fs::remove_dir_all(&dir).unwrap();
}
