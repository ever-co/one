use super::{
    Op, ROUTES,
    model::{Kind, Order, Simulation},
};
use serde_json::{Value, json};

const NOW: i64 = 1_800_000_000_000_000;
const SEC: i64 = 1_000_000;

const CLIENT: &str = "key:account-one:credential-one";
const MANAGER: &str = "user:account-one";

fn request(s: &mut Simulation, caller: &str, op: Op, input: Value, now: i64) -> Value {
    s.execute(caller, op, input, now).unwrap().response
}

#[test]
fn approval_is_a_bound_decision_and_never_reserves_the_quote() {
    let mut s = Simulation::default();
    s.agent_approval = true;
    let q = request(&mut s, CLIENT, Op::Quote, vm(60), NOW);
    let id = json!({"id":q["quoteId"]});
    let approve = json!({"id":q["quoteId"],"decision":"approve","maxNanoUsd":q["totalNanoUsd"]});
    let commit = Op::Commit(Order::Create);
    let pay = confirm(&q, "approval-1");
    assert_eq!(q["approval"], "required");
    assert_eq!(
        q["requester"],
        json!({"kind":"key","accountId":"account-one"})
    );
    assert!(s.execute(CLIENT, commit, pay.clone(), NOW).is_err());
    assert!(
        s.execute(MANAGER, Op::DecideApproval, approve.clone(), NOW)
            .is_err()
    );
    let pending = request(&mut s, CLIENT, Op::RequestApproval, id.clone(), NOW);
    assert_eq!(pending["approval"], "pending");
    assert!(
        !s.execute(CLIENT, Op::RequestApproval, id.clone(), NOW)
            .unwrap()
            .changed
    );
    assert_eq!(pending["expiresAt"], q["expiresAt"]);
    assert_eq!(
        request(&mut s, MANAGER, Op::Usage, json!({}), NOW)["heldNanoUsd"],
        "0"
    );
    assert_eq!(
        request(&mut s, MANAGER, Op::Approvals, json!({}), NOW)["items"],
        json!([pending])
    );
    assert!(!pending.to_string().contains("credential-one"));
    for actor in [
        CLIENT,
        "key:account-one:other",
        "workflow:account-one:w:r",
        "assistant:account-one",
    ] {
        assert!(s.execute(actor, Op::Approvals, json!({}), NOW).is_err());
        assert!(
            s.execute(actor, Op::DecideApproval, approve.clone(), NOW)
                .is_err()
        );
    }
    let mut wrong = approve.clone();
    wrong["maxNanoUsd"] = json!("99999999");
    assert!(s.execute(MANAGER, Op::DecideApproval, wrong, NOW).is_err());
    let approved = request(&mut s, MANAGER, Op::DecideApproval, approve.clone(), NOW);
    assert_eq!(approved["approval"], "approved");
    assert!(
        !s.execute(MANAGER, Op::DecideApproval, approve, NOW)
            .unwrap()
            .changed
    );
    let mut restored: Simulation =
        serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    restored.agent_approval = true;
    assert_eq!(
        request(&mut restored, CLIENT, Op::QuoteStatus, id.clone(), NOW),
        approved
    );
    for other in [MANAGER, "key:account-one:other"] {
        assert!(
            restored
                .execute(other, Op::QuoteStatus, id.clone(), NOW)
                .is_err()
        );
        assert!(restored.execute(other, commit, pay.clone(), NOW).is_err());
    }
    let first = request(&mut restored, CLIENT, commit, pay.clone(), NOW);
    assert!(
        restored
            .execute(CLIENT, Op::QuoteStatus, id, NOW + SEC)
            .is_err()
    );
    assert_eq!(
        request(&mut restored, MANAGER, Op::Approvals, json!({}), NOW + SEC)["items"],
        json!([])
    );
    assert_eq!(
        request(&mut restored, CLIENT, commit, pay, NOW + 400 * SEC),
        first
    );
}

#[test]
fn rejection_is_final_and_approval_never_overrides_expiry_or_policy() {
    let mut s = Simulation::default();
    let old = request(&mut s, CLIENT, Op::Quote, vm(60), NOW);
    s.agent_approval = true;
    let commit = Op::Commit(Order::Create);
    assert!(
        s.execute(CLIENT, commit, confirm(&old, "pre-policy"), NOW)
            .is_err()
    );
    let q = request(&mut s, CLIENT, Op::Quote, vm(60), NOW);
    let id = json!({"id":q["quoteId"]});
    let approve = json!({"id":q["quoteId"],"decision":"approve","maxNanoUsd":q["totalNanoUsd"]});
    request(&mut s, CLIENT, Op::RequestApproval, id.clone(), NOW);
    request(&mut s, MANAGER, Op::DecideApproval, approve.clone(), NOW);
    let mut expired: Simulation =
        serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
    expired.agent_approval = true;
    let deadline = NOW + 300 * SEC;
    assert!(
        expired
            .execute(CLIENT, commit, confirm(&q, "at-expiry"), deadline)
            .is_err()
    );
    assert_eq!(
        request(&mut expired, MANAGER, Op::Approvals, json!({}), deadline)["items"],
        json!([])
    );
    let mut reject = approve.clone();
    reject["decision"] = json!("reject");
    request(&mut s, MANAGER, Op::DecideApproval, reject, NOW + SEC);
    assert!(
        s.execute(MANAGER, Op::DecideApproval, approve, NOW + SEC)
            .is_err()
    );
    assert_eq!(
        request(&mut s, CLIENT, Op::RequestApproval, id, NOW + SEC)["approval"],
        "rejected"
    );
    s.agent_approval = false;
    assert!(
        s.execute(CLIENT, commit, confirm(&q, "rejected-quote"), NOW + SEC)
            .is_err()
    );
    s.agent_approval = true;
    let direct = request(&mut s, MANAGER, Op::Quote, vm(60), NOW + SEC);
    assert!(direct.get("approval").is_none());
    request(
        &mut s,
        MANAGER,
        commit,
        confirm(&direct, "direct-vm"),
        NOW + SEC,
    );
}

#[test]
fn every_automated_resource_requires_a_separate_approval() {
    let mut s = Simulation::default();
    s.agent_approval = true;
    let q = request(&mut s, MANAGER, Op::Quote, vm(1), NOW);
    let vm = request(
        &mut s,
        MANAGER,
        Op::Commit(Order::Create),
        confirm(&q, "owner-vm"),
        NOW,
    );
    let snapshot =
        json!({"kind":"snapshot","gib":32,"region":"test-1","seconds":60,"sourceId":vm["id"]});
    let q = request(&mut s, MANAGER, Op::Quote, snapshot.clone(), NOW);
    let disk = request(
        &mut s,
        MANAGER,
        Op::Commit(Order::Snapshot),
        confirm(&q, "owner-copy"),
        NOW,
    );
    let now = NOW + 2 * SEC;
    let cases = [
        (Order::Snapshot, snapshot),
        (
            Order::Runner,
            json!({"kind":"runner","region":"test-1","size":"c4","seconds":60,"repository":"example/tool","jobRef":"ci-test"}),
        ),
        (
            Order::Restore,
            json!({"kind":"vm","operation":"restore","size":"c4","region":"test-1","seconds":60,"sourceId":disk["id"]}),
        ),
        (
            Order::Start,
            json!({"kind":"vm","operation":"start","size":"c4","region":"test-1","seconds":60,"sourceId":vm["id"]}),
        ),
    ];
    for (i, (order, intent)) in cases.into_iter().enumerate() {
        let q = request(&mut s, CLIENT, Op::Quote, intent, now);
        let pay = confirm(&q, &format!("request-{i}"));
        let commit = Op::Commit(order);
        assert!(s.execute(CLIENT, commit, pay.clone(), now).is_err());
        request(
            &mut s,
            CLIENT,
            Op::RequestApproval,
            json!({"id":q["quoteId"]}),
            now,
        );
        request(
            &mut s,
            MANAGER,
            Op::DecideApproval,
            json!({"id":q["quoteId"],"decision":"approve","maxNanoUsd":q["totalNanoUsd"]}),
            now,
        );
        request(&mut s, CLIENT, commit, pay, now);
    }
}

fn vm(seconds: u32) -> Value {
    json!({"kind":"vm","region":"test-1","imageId":"linux-test","size":"c4","seconds":seconds})
}

fn confirm(quote: &Value, key: &str) -> Value {
    json!({"quoteId":quote["quoteId"],"requestKey":key,"maxNanoUsd":quote["totalNanoUsd"]})
}

fn invoke(s: &mut Simulation, name: &str, input: Value, now: i64) -> Value {
    let r = ROUTES.iter().find(|r| r.name == name).unwrap();
    ever_one_plugin_api::schema::validate(&r.schema(), &input).unwrap();
    s.execute("alice", r.op, input, now).unwrap().response
}

#[test]
fn closing_after_a_restart_reports_the_correct_generation_once() {
    let mut s = Simulation::default();
    let q = request(&mut s, CLIENT, Op::Quote, vm(60), NOW);
    let first = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Create),
        confirm(&q, "first-vm"),
        NOW,
    );
    let op = first["operationId"].as_str().unwrap();
    let (due, opened) = s.opened(op).unwrap();
    assert_eq!(
        due.unix_timestamp_nanos(),
        i128::from(NOW + 60 * SEC) * 1000
    );
    assert_eq!(opened["at"], first["startedAt"]);
    assert_eq!(opened["heldNanoUsd"], "180000");
    assert_eq!(opened["billedSeconds"], 0);
    assert!(s.closed(op, NOW + 60 * SEC - 1).unwrap_err().is_retryable());
    let now = NOW + 61 * SEC;
    let mut intent = vm(600);
    let object = intent.as_object_mut().unwrap();
    object.remove("imageId");
    object.insert("operation".into(), json!("start"));
    object.insert("sourceId".into(), first["id"].clone());
    let q = request(&mut s, CLIENT, Op::Quote, intent, now);
    let next = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Start),
        confirm(&q, "restart-1"),
        now,
    );
    let next_op = next["operationId"].as_str().unwrap();
    s.opened(next_op).unwrap();
    let mut s: Simulation = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    let later = now + 10 * SEC;
    let before = request(&mut s, CLIENT, Op::Usage, json!({}), later);
    let closed = s.closed(op, later).unwrap().unwrap();
    assert_eq!(closed["at"], first["deadline"]);
    assert_eq!(closed["operationId"], first["operationId"]);
    assert_eq!(closed["accruedNanoUsd"], "180000");
    assert_eq!(closed["billedSeconds"], 60);
    assert_eq!(closed["heldNanoUsd"], "0");
    assert_eq!(request(&mut s, CLIENT, Op::Usage, json!({}), later), before);
    let mut s: Simulation = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    assert!(s.closed(op, later).unwrap().is_none());
    assert!(s.closed(next_op, later).is_err());
    let stop = json!({"id":first["id"],"requestKey":"stop-again"});
    request(&mut s, CLIENT, Op::Stop(Kind::Vm), stop, now + 61 * SEC);
    let stopped = s.closed(next_op, now + 61 * SEC).unwrap().unwrap();
    assert_eq!(stopped["billedSeconds"], 61);
    assert_eq!(stopped["accruedNanoUsd"], "183000");
    assert_eq!(stopped["releasedNanoUsd"], "1617000");
    assert!(s.closed(next_op, now + 600 * SEC).unwrap().is_none());
}

#[test]
fn interval_notifications_exclude_caller_and_job_metadata() {
    let mut s = Simulation::default();
    let job = json!({"kind":"runner","region":"test-1","size":"c8","seconds":125,
                     "repository":"example/private","jobRef":"private-attempt"});
    let q = request(&mut s, CLIENT, Op::Quote, job, NOW);
    let result = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Runner),
        confirm(&q, "request-1"),
        NOW,
    );
    let op = result["operationId"].as_str().unwrap();
    let (_, opened) = s.opened(op).unwrap();
    request(
        &mut s,
        CLIENT,
        Op::Stop(Kind::Runner),
        json!({"id":result["id"],"requestKey":"cancel-1"}),
        NOW + 1,
    );
    let closed = s.closed(op, NOW + 1).unwrap().unwrap();
    assert_eq!(closed["billedSeconds"], 1);
    assert_eq!(closed["accruedNanoUsd"], "6000");
    assert_eq!(closed["releasedNanoUsd"], "744000");
    for event in [opened, closed] {
        let fields = super::events::FIELDS;
        assert_eq!(event.as_object().unwrap().len(), fields.len());
        assert!(fields.iter().all(|field| event.get(*field).is_some()));
        let serialized = event.to_string();
        for forbidden in [
            "private",
            "request-1",
            "cancel-1",
            "account-one",
            "credential-one",
            "sim_quote_",
        ] {
            assert!(!serialized.contains(forbidden));
        }
    }
}

#[test]
fn snapshot_event_uses_the_delivered_size_and_legacy_rows_are_quiet() {
    let mut s = Simulation::default();
    let q = request(&mut s, CLIENT, Op::Quote, vm(60), NOW);
    let vm = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Create),
        confirm(&q, "for-copy"),
        NOW,
    );
    let mut old = serde_json::to_value(s).unwrap();
    old.as_object_mut().unwrap().remove("pending_closes");
    let mut s: Simulation = serde_json::from_value(old).unwrap();
    assert!(
        s.closed(vm["operationId"].as_str().unwrap(), NOW + 60 * SEC)
            .unwrap()
            .is_none()
    );
    let q = request(
        &mut s,
        CLIENT,
        Op::Quote,
        json!({"kind":"snapshot","region":"test-1","sourceId":vm["id"],"gib":64,"seconds":10}),
        NOW + 60 * SEC,
    );
    let copy = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Snapshot),
        confirm(&q, "copy-001"),
        NOW + 60 * SEC,
    );
    let op = copy["operationId"].as_str().unwrap();
    let (_, opened) = s.opened(op).unwrap();
    assert_eq!(opened["heldNanoUsd"], "2240");
    assert_eq!(opened["releasedNanoUsd"], "2240");
    let closed = s.closed(op, NOW + 86400 * SEC).unwrap().unwrap();
    assert_eq!(closed["at"], copy["deadline"]);
    assert_eq!(closed["accruedNanoUsd"], "2240");
    assert_eq!(closed["releasedNanoUsd"], "2240");
    assert_eq!(closed["heldNanoUsd"], "0");
}

#[test]
fn replay_and_stop_an_interval_once() {
    let mut s = Simulation::default();
    let q = invoke(&mut s, "compute.rentals.quote", vm(600), NOW);
    assert_eq!(q["totalNanoUsd"], "1800000");
    let pay = confirm(&q, "first-vm");
    let guest = invoke(&mut s, "compute.rentals.create", pay.clone(), NOW);
    assert_eq!(guest["heldNanoUsd"], "1800000");
    let mut s: Simulation = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    let stop = json!({"id":guest["id"],"requestKey":"stop-this"});
    let ended = invoke(&mut s, "compute.rentals.stop", stop.clone(), NOW + 61 * SEC);
    assert_eq!(ended["accruedNanoUsd"], "183000");
    assert_eq!(ended["releasedNanoUsd"], "1617000");
    assert_eq!(ended["heldNanoUsd"], "0");
    assert_eq!(ended["state"], "stopped");
    let after_clock_change = invoke(
        &mut s,
        "compute.rentals.get",
        json!({"id":guest["id"]}),
        NOW + 60 * SEC,
    );
    assert_eq!(after_clock_change, ended);
    assert_eq!(
        invoke(&mut s, "compute.rentals.stop", stop, NOW + 62 * SEC),
        ended
    );
    assert_eq!(
        invoke(&mut s, "compute.rentals.create", pay, NOW + 700 * SEC),
        guest
    );
    let list = invoke(&mut s, "compute.rentals.list", json!({}), NOW + 700 * SEC);
    assert_eq!(list["items"], json!([ended]));
}

#[test]
fn quote_is_bound_to_a_caller_action_and_ceiling() {
    let mut s = Simulation::default();
    let q = invoke(&mut s, "compute.rentals.quote", vm(1), NOW);
    let mut pay = confirm(&q, "request0");
    let create = Op::Commit(Order::Create);
    assert_eq!(q["totalNanoUsd"], "3000");
    assert!(s.execute("other", create, pay.clone(), NOW).is_err());
    assert!(
        s.execute("alice", Op::Commit(Order::Runner), pay.clone(), NOW)
            .is_err()
    );
    assert!(
        s.execute("alice", create, pay.clone(), NOW + 300 * SEC)
            .is_err()
    );
    for bad in ["+3000", "2999", "3000.0", "18446744073709551616"] {
        pay["maxNanoUsd"] = json!(bad);
        assert!(s.execute("alice", create, pay.clone(), NOW).is_err());
    }
    assert_eq!(
        invoke(&mut s, "compute.rentals.list", json!({}), NOW)["items"],
        json!([])
    );
    let good = confirm(&q, "request0");
    let guest = invoke(&mut s, "compute.rentals.create", good, NOW);
    assert!(s.execute("alice", create, pay, NOW).is_err());
    assert!(
        s.execute("alice", create, confirm(&q, "request1"), NOW)
            .is_err()
    );
    let info = invoke(
        &mut s,
        "compute.rentals.get",
        json!({"id":guest["id"]}),
        NOW + 2 * SEC,
    );
    assert_eq!(info["billedSeconds"], 1);
    assert_eq!(info["state"], "stopped");
}

#[test]
fn storage_uses_the_captured_disk_and_historical_rate_after_reload() {
    let mut s = Simulation::default();
    let q = invoke(&mut s, "compute.rentals.quote", vm(10), NOW);
    let guest = invoke(
        &mut s,
        "compute.rentals.create",
        confirm(&q, "create-vm"),
        NOW,
    );
    let capture =
        json!({"kind":"snapshot","region":"test-1","seconds":10,"sourceId":guest["id"],"gib":64});
    let q = invoke(&mut s, "compute.rentals.quote", capture, NOW);
    let copy = invoke(
        &mut s,
        "compute.snapshots.create",
        confirm(&q, "snapshot"),
        NOW,
    );
    let mut journal = serde_json::to_value(s).unwrap();
    let quote = &mut journal["leases"][1]["quote"];
    assert_eq!(quote["disk_gib"], 32);
    assert_eq!(quote["storage_unit_rate"], 7);
    // Reopen a legacy journal from before storage terms were recorded separately.
    let fields = quote.as_object_mut().unwrap();
    fields.remove("disk_gib");
    fields.remove("storage_unit_rate");
    let get = json!({"id":copy["id"]});
    let mut old = serde_json::from_value(journal.clone()).unwrap();
    assert_eq!(
        invoke(&mut old, "compute.snapshots.get", get.clone(), NOW),
        copy
    );
    // A previous offer had a 40 GiB disk and cost 3 nano-USD per GiB-second.
    let quote = &mut journal["leases"][1]["quote"];
    quote["version"] = json!("historical");
    quote["disk_gib"] = json!(40);
    quote["storage_unit_rate"] = json!(3);
    quote["rate"] = json!(192);
    quote["maximum"] = json!(1920);
    let mut old = serde_json::from_value(journal).unwrap();
    let item = invoke(&mut old, "compute.snapshots.get", get, NOW + SEC);
    assert_eq!(item["gib"], 40);
    assert_eq!(item["accruedNanoUsd"], "120");
    assert_eq!(item["heldNanoUsd"], "1080");
    assert_eq!(item["releasedNanoUsd"], "720");
    let restore = json!({"kind":"vm","region":"test-1","operation":"restore","size":"c4","seconds":60,"sourceId":copy["id"]});
    assert!(old.execute("alice", Op::Quote, restore, NOW + SEC).is_err());
}

#[test]
fn snapshot_bound_restore_and_restart_across_clients() {
    let mut s = Simulation::default();
    let q = invoke(&mut s, "compute.rentals.quote", vm(10), NOW);
    let guest = invoke(
        &mut s,
        "compute.rentals.create",
        confirm(&q, "request0"),
        NOW,
    );
    let mut capture = json!({"kind":"snapshot","region":"test-1","seconds":86400,"sourceId":guest["id"],"gib":31});
    assert!(s.execute("alice", Op::Quote, capture.clone(), NOW).is_err());
    capture["gib"] = json!(64);
    let q = invoke(&mut s, "compute.rentals.quote", capture, NOW);
    assert_eq!(q["totalNanoUsd"], "38707200");
    let copy = invoke(
        &mut s,
        "compute.snapshots.create",
        confirm(&q, "request1"),
        NOW,
    );
    assert_eq!(copy["heldNanoUsd"], "19353600");
    assert_eq!(copy["releasedNanoUsd"], "19353600");
    let restore = json!({"kind":"vm","region":"test-1","operation":"restore","size":"c4","seconds":60,"sourceId":copy["id"]});
    let q = invoke(&mut s, "compute.rentals.quote", restore, NOW);
    let mut pay = confirm(&q, "request2");
    pay["id"] = guest["id"].clone();
    assert!(
        s.execute("alice", Op::Commit(Order::Restore), pay.clone(), NOW)
            .is_err()
    );
    pay["id"] = copy["id"].clone();
    let restored = invoke(&mut s, "compute.snapshots.restore", pay.clone(), NOW);
    assert_ne!(restored["id"], guest["id"]);
    assert_eq!(
        invoke(
            &mut s,
            "compute.snapshots.restore",
            confirm(&q, "request2"),
            NOW
        ),
        restored
    );
    pay["id"] = guest["id"].clone();
    assert!(
        s.execute("alice", Op::Commit(Order::Restore), pay, NOW)
            .is_err()
    );
    let start = json!({"kind":"vm","region":"test-1","operation":"start","size":"c4","seconds":1,"sourceId":guest["id"]});
    assert!(s.execute("alice", Op::Quote, start.clone(), NOW).is_err());
    let q = invoke(
        &mut s,
        "compute.rentals.quote",
        start.clone(),
        NOW + 10 * SEC,
    );
    let other = invoke(&mut s, "compute.rentals.quote", start, NOW + 10 * SEC);
    let restarted = invoke(
        &mut s,
        "compute.rentals.start",
        confirm(&q, "request3"),
        NOW + 10 * SEC,
    );
    assert_eq!(restarted["id"], guest["id"]);
    assert_ne!(restarted["operationId"], guest["operationId"]);
    assert!(
        s.execute(
            "alice",
            Op::Commit(Order::Start),
            confirm(&other, "request4"),
            NOW + 12 * SEC
        )
        .is_err()
    );
    let info = invoke(
        &mut s,
        "compute.snapshots.get",
        json!({"id":copy["id"]}),
        NOW + 86400 * SEC,
    );
    assert_eq!(info["state"], "expired");
    assert_eq!(info["accruedNanoUsd"], "19353600");
}

#[test]
fn one_job_attempt_and_no_per_poll_rounding() {
    let mut s = Simulation::default();
    let job = json!({"kind":"runner","region":"test-1","seconds":180,"size":"c8","repository":"team/repo","jobRef":"build-1"});
    let q = invoke(&mut s, "compute.rentals.quote", job.clone(), NOW);
    let r = invoke(
        &mut s,
        "compute.runners.create",
        confirm(&q, "ci-try-1"),
        NOW,
    );
    let q = invoke(&mut s, "compute.rentals.quote", job, NOW);
    assert!(
        s.execute(
            "alice",
            Op::Commit(Order::Runner),
            confirm(&q, "ci-try-2"),
            NOW
        )
        .is_err()
    );
    let id = json!({"id":r["id"]});
    for t in 1..10 {
        let v = invoke(&mut s, "compute.runners.get", id.clone(), NOW + t * 1000);
        assert_eq!(v["accruedNanoUsd"], "6000");
    }
    let cancel = json!({"id":r["id"],"requestKey":"ci-cancel-1"});
    let v = invoke(&mut s, "compute.runners.cancel", cancel, NOW + 125 * SEC);
    assert_eq!(v["state"], "cancelled");
    assert_eq!(v["accruedNanoUsd"], "750000");
    assert!(s.execute("alice", Op::Get(Kind::Vm), id, NOW).is_err());
}

#[test]
fn each_kind_settles_exactly_one_second() {
    let mut s = Simulation::default();
    let mut source = Value::Null;
    for (resource, expected, state) in [
        ("rentals", "3000", "stopped"),
        ("runners", "6000", "completed"),
        ("snapshots", "224", "expired"),
    ] {
        let intent = match resource {
            "rentals" => vm(1),
            "runners" => json!({"kind":"runner","size":"c8","region":"test-1","seconds":1,
                "repository":"team/repo","jobRef":"build-1"}),
            _ => {
                json!({"kind":"snapshot","gib":32,"region":"test-1","seconds":1,"sourceId":source})
            }
        };
        let q = invoke(&mut s, "compute.rentals.quote", intent, NOW);
        assert_eq!(q["totalNanoUsd"], expected);
        let created = invoke(
            &mut s,
            &format!("compute.{resource}.create"),
            confirm(&q, &format!("one-second-{resource}")),
            NOW,
        );
        if resource == "rentals" {
            source = created["id"].clone();
        }
        let done = invoke(
            &mut s,
            &format!("compute.{resource}.get"),
            json!({"id":created["id"]}),
            NOW + SEC,
        );
        assert_eq!(done["billedSeconds"], 1);
        assert_eq!(done["accruedNanoUsd"], expected);
        assert_eq!(done["heldNanoUsd"], "0");
        assert_eq!(done["state"], state);
    }
}

#[test]
fn unused_quote_limits_are_per_credential_and_expire() {
    let mut s = Simulation::default();
    for _ in 0..32 {
        invoke(&mut s, "compute.rentals.quote", vm(1), NOW);
    }
    assert!(s.execute("alice", Op::Quote, vm(1), NOW).is_err());
    assert!(s.execute("bob", Op::Quote, vm(1), NOW).is_ok());
    invoke(&mut s, "compute.rentals.quote", vm(1), NOW + 300 * SEC);
}

#[test]
fn usage_history_counts_each_generation_and_carries_subcent_amounts() {
    let mut s = Simulation::default();
    let empty = invoke(&mut s, "compute.rentals.usage", json!({}), NOW);
    assert_eq!(empty["availableNanoUsd"], "100000000000");
    assert_eq!(empty["periods"], json!([]));
    assert_eq!(empty["items"], json!([]));
    let first = invoke(&mut s, "compute.rentals.quote", vm(3600), NOW);
    let guest = invoke(
        &mut s,
        "compute.rentals.create",
        confirm(&first, "first-vm"),
        NOW,
    );
    let t = NOW + 3333 * SEC;
    let at = invoke(&mut s, "compute.rentals.usage", json!({}), t);
    assert_eq!(at["accruedNanoUsd"], "9999000");
    assert_eq!(at["wholeCents"], "0");
    assert_eq!(at["heldNanoUsd"], "801000");
    assert_eq!(at["availableNanoUsd"], "99989200000");
    invoke(
        &mut s,
        "compute.rentals.stop",
        json!({"id":guest["id"],"requestKey":"stop-this"}),
        t,
    );
    let q = invoke(
        &mut s,
        "compute.rentals.quote",
        json!({
            "kind":"vm","region":"test-1","operation":"start","sourceId":guest["id"],"size":"c4","seconds":1
        }),
        t,
    );
    let next = invoke(&mut s, "compute.rentals.start", confirm(&q, "next-vm-1"), t);
    let done = invoke(&mut s, "compute.rentals.usage", json!({}), t + SEC);
    assert_eq!(done["wholeCents"], "1");
    assert_eq!(done["remainderNanoUsd"], "2000");
    assert_eq!(done["accruedNanoUsd"], "10002000");
    assert_eq!(done["availableNanoUsd"], "99989998000");
    assert_eq!(done["heldNanoUsd"], "0");
    assert_eq!(done["items"][0]["operationId"], next["operationId"]);
    assert_eq!(done["items"][1]["operationId"], guest["operationId"]);
    assert_eq!(
        invoke(&mut s, "compute.rentals.usage", json!({}), t + SEC),
        done
    );
}

#[test]
fn periods_split_cumulative_seconds_and_carry_credit_across_a_year() {
    let mut s = Simulation::default();
    let midnight = 1_798_761_600 * SEC; // 2027-01-01T00:00:00Z
    let start = midnight - 3333 * SEC + SEC / 2;
    let q = invoke(&mut s, "compute.rentals.quote", vm(3334), start);
    invoke(
        &mut s,
        "compute.rentals.create",
        confirm(&q, "new-year"),
        start,
    );
    let at = invoke(&mut s, "compute.rentals.usage", json!({}), midnight);
    assert_eq!(at["periods"].as_array().unwrap().len(), 1);
    assert_eq!(at["periods"][0]["month"], "2026-12");
    assert_eq!(at["periods"][0]["remainderNanoUsd"], "9999000");
    let now = midnight + 2 * SEC;
    let done = invoke(&mut s, "compute.rentals.usage", json!({}), now);
    assert_eq!(done["periods"][1], at["periods"][0]);
    assert_eq!(
        done["periods"][0],
        json!({
            "month":"2027-01","vmNanoUsd":"3000","runnerNanoUsd":"0","snapshotNanoUsd":"0",
            "accruedNanoUsd":"3000","openingRemainderNanoUsd":"9999000",
            "wholeCents":"1","remainderNanoUsd":"2000"
        })
    );
    assert_eq!(done["accruedNanoUsd"], "10002000");
    let mut reloaded = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    assert_eq!(
        invoke(&mut reloaded, "compute.rentals.usage", json!({}), now),
        done
    );
}

#[test]
fn periods_count_a_runner_once_and_keep_snapshot_storage_separate() {
    let mut s = Simulation::default();
    let q = invoke(&mut s, "compute.rentals.quote", vm(1), NOW);
    let guest = invoke(
        &mut s,
        "compute.rentals.create",
        confirm(&q, "period-vm"),
        NOW,
    );
    let capture = json!({"kind":"snapshot","region":"test-1","seconds":86400,"sourceId":guest["id"],"gib":64});
    let q = invoke(&mut s, "compute.rentals.quote", capture, NOW);
    invoke(
        &mut s,
        "compute.snapshots.create",
        confirm(&q, "period-disk"),
        NOW,
    );
    let job = json!({"kind":"runner","region":"test-1","size":"c8","seconds":125,
                     "repository":"example/repo","jobRef":"build-42-1"});
    let q = invoke(&mut s, "compute.rentals.quote", job, NOW);
    invoke(
        &mut s,
        "compute.runners.create",
        confirm(&q, "period-job"),
        NOW,
    );
    let done = invoke(
        &mut s,
        "compute.rentals.usage",
        json!({}),
        NOW + 86400 * SEC,
    );
    let month = &done["periods"][0];
    assert_eq!(month["vmNanoUsd"], "3000");
    assert_eq!(month["runnerNanoUsd"], "750000");
    assert_eq!(month["snapshotNanoUsd"], "19353600");
    assert_eq!(month["accruedNanoUsd"], done["accruedNanoUsd"]);
    assert_eq!(month["wholeCents"], "2");
    assert_eq!(month["remainderNanoUsd"], "106600");
}

#[test]
fn active_reservations_compete_for_one_budget() {
    let mut s = Simulation::default();
    let mut intent = vm(2_678_400);
    intent["size"] = json!("c32");
    let first = invoke(&mut s, "compute.rentals.quote", intent.clone(), NOW);
    let second = invoke(&mut s, "compute.rentals.quote", intent, NOW);
    let guest = invoke(
        &mut s,
        "compute.rentals.create",
        confirm(&first, "large-001"),
        NOW,
    );
    let second = confirm(&second, "large-002");
    assert!(
        s.execute("alice", Op::Commit(Order::Create), second.clone(), NOW)
            .is_err()
    );
    invoke(
        &mut s,
        "compute.rentals.stop",
        json!({"id":guest["id"],"requestKey":"stop-large"}),
        NOW + SEC,
    );
    invoke(&mut s, "compute.rentals.create", second, NOW + SEC);
}
