//! Fault exercises for the delivery boundary, built only for the compute crate's tests.
//! Use real admitted orders and the real interval meter. The controller and this stand-in
//! can each forget a reply and reload their own persisted state. No shell, files or network.

use super::{
    BTreeMap, Deserialize, Kind, Lease, Op, Order, SECOND, Serialize, Simulation, Value, json,
};
use std::collections::BTreeSet;

const TEAM: &str = "team-01";
const T: i64 = 1_800_000_000_000_000;

#[derive(Deserialize, Serialize)]
struct Disk {
    generation: String,
    marker: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Host {
    team: String,
    now: i64,
    disks: BTreeMap<String, Disk>,
    deliveries: BTreeMap<String, Lease>,
    cancelled: BTreeSet<String>,
}

impl Host {
    fn new() -> Self {
        Self {
            team: TEAM.into(),
            now: T,
            disks: BTreeMap::new(),
            deliveries: BTreeMap::new(),
            cancelled: BTreeSet::new(),
        }
    }

    // Only the host clock advances. The controller need not be reachable.
    fn advance(&mut self, seconds: i64) {
        assert!(seconds >= 0);
        self.now += seconds * SECOND;
    }

    fn source(&self, order: &Lease) -> Result<&Disk, &'static str> {
        let id = order.quote.intent["sourceId"].as_str().ok_or("source")?;
        let disk = self.disks.get(id).ok_or("disk")?;
        if order.quote.source_generation.as_ref() != Some(&disk.generation) {
            return Err("stale source");
        }
        let source = &self.deliveries[&disk.generation];
        match order.quote.order {
            Order::Start if id != order.id || source.state(self.now) != "stopped" => {
                return Err("invalid restart");
            }
            Order::Snapshot if source.quote.kind != Kind::Vm => return Err("invalid capture"),
            Order::Restore if source.quote.kind != Kind::Snapshot => return Err("invalid copy"),
            _ => {}
        }
        if source.state(self.now) == "expired" {
            return Err("expired source");
        }
        Ok(disk)
    }

    // The operation ID is fixed before delivery. A replay returns the persisted
    // acknowledgment, including the first start time, even after expiry.
    fn ensure(&mut self, team: &str, order: &Lease) -> Result<&Lease, &'static str> {
        if team != self.team {
            return Err("workspace");
        }
        let generation = &order.generation;
        if self.cancelled.contains(generation) {
            return Err("cancelled");
        }
        if let Some(first) = self.deliveries.get(generation) {
            if first.id != order.id || json!(first.quote) != json!(order.quote) {
                return Err("changed assignment");
            }
        } else {
            if order.stop.is_some() || self.now < order.start {
                return Err("invalid order");
            }
            if let Some(current) = self.disks.get(&order.id) {
                if self.now < self.deliveries[&current.generation].end() {
                    return Err("writer still active");
                }
                if order.quote.order != Order::Start {
                    return Err("disk already exists");
                }
            }
            let marker = match order.quote.order {
                Order::Start | Order::Snapshot | Order::Restore => {
                    self.source(order)?.marker.clone()
                }
                Order::Create | Order::Runner => None,
            };
            let delivered = Lease {
                id: order.id.clone(),
                generation: generation.clone(),
                quote_id: order.quote_id.clone(),
                quote: order.quote.clone(),
                start: self.now,
                stop: None,
                placement: None,
            };
            self.disks.insert(
                order.id.clone(),
                Disk {
                    generation: generation.clone(),
                    marker,
                },
            );
            self.deliveries.insert(generation.clone(), delivered);
        }
        Ok(&self.deliveries[generation])
    }

    // Access requires the live generation, not merely a known disk or an old reply.
    fn access(&mut self, team: &str, generation: &str) -> Option<&mut Option<String>> {
        let lease = self.deliveries.get(generation)?;
        let disk = self.disks.get_mut(&lease.id)?;
        (team == self.team
            && lease.quote.kind != Kind::Snapshot
            && disk.generation == generation
            && self.now < lease.end())
        .then_some(&mut disk.marker)
    }

    fn fence(&mut self, team: &str, generation: &str) -> bool {
        if team != self.team {
            return false;
        }
        if let Some(lease) = self.deliveries.get_mut(generation) {
            if self.now < lease.end() {
                lease.stop = Some(self.now);
            }
        } else {
            // Cancellation can reach the driver before the assignment does.
            self.cancelled.insert(generation.to_owned());
        }
        true
    }
}

fn reload<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
    serde_json::from_slice(&serde_json::to_vec(value).unwrap()).unwrap()
}

fn vm(seconds: u32) -> Value {
    json!({"kind":"vm","size":"c4","imageId":"linux-test","region":"test-1","seconds":seconds})
}

// The public simulator assumes zero boot delay. Its accepted intent and operation ID
// are the work ticket. The host supplies its own observed start for this exercise.
fn admit(sim: &mut Simulation, now: i64, order: Order, intent: Value) -> Lease {
    let q = sim
        .execute("user:manager", Op::Quote, intent, now)
        .unwrap()
        .response;
    let input = json!({
        "quoteId":q["quoteId"], "maxNanoUsd":q["totalNanoUsd"],
        "requestKey":format!("accepted-{}",sim.leases.len())
    });
    let receipt = sim
        .execute("user:manager", Op::Commit(order), input.clone(), now)
        .unwrap();
    let replay = sim
        .execute("user:manager", Op::Commit(order), input, now)
        .unwrap();
    assert!(!replay.changed);
    assert_eq!(receipt.response, replay.response);
    let admitted = sim.leases.last().unwrap();
    assert_eq!(receipt.response["operationId"], admitted.generation);
    reload(admitted)
}

fn restart(sim: &mut Simulation, now: i64, source: &Lease) -> Lease {
    admit(
        sim,
        now,
        Order::Start,
        json!({
            "kind":"vm","operation":"start","sourceId":source.id,"size":"c4",
            "region":"test-1","seconds":600
        }),
    )
}

#[test]
fn lost_acknowledgement_preserves_one_disk_one_hold_and_the_delivery_time() {
    let mut controller = Simulation::default();
    let mut host = Host::new();
    let first = admit(&mut controller, T, Order::Create, vm(600));
    assert_eq!(controller.exposure(T), 1_800_000);
    host.advance(30);
    host.ensure(TEAM, &first).unwrap(); // Response lost before the controller receives it.
    host.advance(12);
    let mut controller: Simulation = reload(&controller);
    let mut host: Host = reload(&host);
    let ticket = &controller.leases[0];
    assert_eq!(host.ensure(TEAM, ticket).unwrap().start, T + 30 * SECOND);
    assert_eq!(host.disks.len(), 1);
    assert_eq!(host.deliveries.len(), 1);
    assert_eq!(controller.exposure(host.now), 1_800_000);
    let mut forged: Lease = reload(ticket);
    forged.quote.seconds += 1;
    assert!(matches!(
        host.ensure(TEAM, &forged),
        Err("changed assignment")
    ));
    assert!(matches!(host.ensure("other", ticket), Err("workspace")));
    assert!(host.access("other", &first.generation).is_none());
    *host.access(TEAM, &first.generation).unwrap() = Some("disk-marker".into());

    host.advance(49);
    let stopped_at = host.now;
    let stop = json!({"id":first.id,"requestKey":"stop-early"});
    controller
        .execute("user:manager", Op::Stop(Kind::Vm), stop, stopped_at)
        .unwrap();
    assert!(host.fence(TEAM, &first.generation));
    host.advance(5);
    assert!(host.fence(TEAM, &first.generation));
    let observed = host.ensure(TEAM, &first).unwrap();
    assert_eq!(observed.end(), stopped_at);
    let receipt = observed.view(stopped_at).unwrap();
    assert_eq!(receipt["billedSeconds"], 61);
    assert_eq!(receipt["accruedNanoUsd"], "183000");
    assert_eq!(receipt["releasedNanoUsd"], "1617000");
    assert_eq!(receipt["heldNanoUsd"], "0");

    // Rebuild usage from confirmed delivery, independently of the immediate API
    // simulator. The original controller admission time is not a delivery receipt.
    let confirmed = Simulation {
        leases: vec![reload(observed)],
        ..Simulation::default()
    };
    let usage = confirmed.usage(stopped_at).unwrap();
    assert_eq!(usage["accruedNanoUsd"], "183000");
    assert_eq!(usage["periods"][0]["vmNanoUsd"], "183000");
    assert_eq!(usage["items"][0], receipt);

    let next = restart(&mut controller, host.now, &first);
    host.ensure(TEAM, &next).unwrap();
    assert_eq!(next.id, first.id);
    assert_ne!(next.generation, first.generation);
    assert!(host.fence(TEAM, &first.generation));
    assert!(host.access(TEAM, &first.generation).is_none());
    assert_eq!(
        host.access(TEAM, &next.generation).unwrap().as_deref(),
        Some("disk-marker")
    );
}

#[test]
fn partition_blocks_second_writer_until_independent_expiry() {
    let mut controller = Simulation::default();
    let mut host = Host::new();
    let first = admit(&mut controller, T, Order::Create, vm(60));
    host.advance(30);
    host.ensure(TEAM, &first).unwrap();
    // The optimistic controller clock says the first interval ended. A placement at
    // this point would overlap the delayed host. The disk owner has the last word.
    host.advance(30);
    let next = restart(&mut controller, host.now, &first);
    assert!(matches!(
        host.ensure(TEAM, &next),
        Err("writer still active")
    ));
    assert_eq!(host.deliveries.len(), 1);
    assert!(!host.fence("other", &first.generation));
    host.advance(29);
    assert!(host.access(TEAM, &first.generation).is_some());
    host.advance(1);
    assert!(host.access(TEAM, &first.generation).is_none());
    let mut host: Host = reload(&host);
    host.ensure(TEAM, &next).unwrap();
    host.advance(1);
    let now = host.now;
    assert_eq!(host.ensure(TEAM, &first).unwrap().billed(now), 60);
    assert_eq!(host.disks[&first.id].generation, next.generation);
    assert!(host.access(TEAM, &first.generation).is_none());
    assert!(host.access(TEAM, &next.generation).is_some());
}

#[test]
fn cancellation_precedes_a_delayed_assignment_and_never_opens_an_interval() {
    let mut host = Host::new();
    let ticket = admit(&mut Simulation::default(), T, Order::Create, vm(600));
    assert!(host.fence(TEAM, &ticket.generation));
    let mut host: Host = reload(&host);
    host.advance(600);
    assert!(matches!(host.ensure(TEAM, &ticket), Err("cancelled")));
    assert!(host.disks.is_empty());
    assert!(host.deliveries.is_empty());
}

#[test]
fn restore_keeps_a_point_in_time_copy_and_rejects_an_expired_source() {
    let mut controller = Simulation::default();
    let mut host = Host::new();
    let vm = admit(&mut controller, T, Order::Create, vm(600));
    host.ensure(TEAM, &vm).unwrap();
    *host.access(TEAM, &vm.generation).unwrap() = Some("before".into());
    let copy = admit(
        &mut controller,
        T,
        Order::Snapshot,
        json!({
            "kind":"snapshot","gib":32,"seconds":60,"region":"test-1","sourceId":vm.id
        }),
    );
    host.ensure(TEAM, &copy).unwrap();
    assert!(host.access(TEAM, &copy.generation).is_none());
    *host.access(TEAM, &vm.generation).unwrap() = Some("after".into());
    let intent = json!({"kind":"vm","operation":"restore","size":"c4","seconds":600,
                        "region":"test-1","sourceId":copy.id});
    let restore = admit(&mut controller, T, Order::Restore, intent.clone());
    let late = admit(&mut controller, T, Order::Restore, intent);
    assert!(matches!(host.ensure("other", &restore), Err("workspace")));
    host.ensure(TEAM, &restore).unwrap();
    assert_ne!(restore.id, vm.id);
    let recovered = host.access(TEAM, &restore.generation).unwrap();
    assert_eq!(recovered.as_deref(), Some("before"));
    *recovered = Some("independent".into());
    assert_eq!(host.disks[&copy.id].marker.as_deref(), Some("before"));
    assert_eq!(host.disks[&vm.id].marker.as_deref(), Some("after"));
    host.advance(60);
    assert!(matches!(host.ensure(TEAM, &late), Err("expired source")));
    assert!(!host.disks.contains_key(&late.id));
}

#[test]
fn a_capture_for_an_old_generation_cannot_read_the_restarted_disk() {
    let mut controller = Simulation::default();
    let mut host = Host::new();
    let first = admit(&mut controller, T, Order::Create, vm(60));
    host.ensure(TEAM, &first).unwrap();
    let delayed = admit(
        &mut controller,
        T,
        Order::Snapshot,
        json!({
            "kind":"snapshot","gib":32,"seconds":600,"region":"test-1","sourceId":first.id
        }),
    );
    host.advance(60);
    let next = restart(&mut controller, host.now, &first);
    let mut wrong_disk: Lease = reload(&next);
    wrong_disk.id = "unrelated".to_owned();
    assert!(matches!(
        host.ensure(TEAM, &wrong_disk),
        Err("invalid restart")
    ));
    host.ensure(TEAM, &next).unwrap();
    *host.access(TEAM, &next.generation).unwrap() = Some("new session".into());
    assert!(matches!(host.ensure(TEAM, &delayed), Err("stale source")));
    assert!(!host.disks.contains_key(&delayed.id));
    assert_eq!(host.disks.len(), 1);
}

#[test]
fn one_runner_attempt_uses_one_clean_disk_and_excludes_queue_time() {
    let mut controller = Simulation::default();
    let mut host = Host::new();
    let job = |id: &str| {
        json!({"kind":"runner","size":"c8","region":"test-1",
        "seconds":125,"repository":"example/repo","jobRef":id})
    };
    let first = admit(&mut controller, T, Order::Runner, job("build-1"));
    host.advance(60);
    let delivery = host.now;
    assert_eq!(host.ensure(TEAM, &first).unwrap().accrued(delivery), 0);
    *host.access(TEAM, &first.generation).unwrap() = Some("first job".into());
    host.advance(1);
    let first_second = host.now;
    assert_eq!(
        host.ensure(TEAM, &first).unwrap().accrued(first_second),
        6_000
    );
    host.advance(124);
    let now = host.now;
    assert!(host.access(TEAM, &first.generation).is_none());
    assert_eq!(host.ensure(TEAM, &first).unwrap().accrued(now), 750_000);
    let second = admit(&mut controller, now, Order::Runner, job("build-2"));
    host.ensure(TEAM, &second).unwrap();
    assert_ne!(first.id, second.id);
    assert!(host.access(TEAM, &second.generation).unwrap().is_none());
    assert_eq!(host.disks.len(), 2);
}
