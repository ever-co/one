use super::{
    CLIENT, Kind, MANAGER, NOW, Op, Order, SEC, Simulation, Value, confirm, json, policy, request,
    reviewed, vm,
};

fn queue() -> Simulation {
    let mut s = Simulation::default();
    s.queued_delivery = true;
    s
}

fn submit(s: &mut Simulation, kind: Order, intent: Value, key: &str, at: i64) -> Value {
    let q = request(s, MANAGER, Op::Quote, intent, at);
    assert_eq!(q["queuedDelivery"], true);
    assert_eq!(q["placementWindowSeconds"], 120);
    let receipt = request(s, MANAGER, Op::Commit(kind), confirm(&q, key), at);
    assert_eq!(receipt["heldNanoUsd"], q["totalNanoUsd"]);
    assert_eq!(receipt["state"], "queued");
    for absent in ["startedAt", "deadline", "endedAt", "recoverUntil"] {
        assert!(receipt.get(absent).is_none());
    }
    receipt
}

fn op(r: &Value) -> &str {
    r["operationId"].as_str().unwrap()
}

fn withdrawal(q: &Value, lease: &Value) -> Value {
    json!({"decision":"withdraw","id":q["quoteId"],"operationId":lease["operationId"],
           "maxNanoUsd":q["totalNanoUsd"]})
}

#[test]
fn withdrawing_after_quote_expiry_releases_both_budgets_and_never_issues_a_new_order() {
    let mut s = queue();
    s.agent_limits = Some(policy(2_000_000, 1));
    let q = reviewed(&mut s, CLIENT, vm(600));
    let create = Op::Commit(Order::Create);
    let input = confirm(&q, "withdraw-vm");
    let accepted = request(&mut s, CLIENT, create, input.clone(), NOW + 299 * SEC);
    let now = NOW + 301 * SEC;
    let rows = request(&mut s, MANAGER, Op::Approvals, json!({}), now);
    assert_eq!(rows["items"], json!([]));
    assert_eq!(rows["queued"][0]["operationId"], accepted["operationId"]);
    assert_eq!(
        rows["queued"][0]["placementDeadline"],
        accepted["placementDeadline"]
    );
    assert_eq!(rows["queued"][0]["expiresAt"], q["expiresAt"]);
    assert!(!rows.to_string().contains("credential-one"));
    let decision = withdrawal(&q, &accepted);
    assert!(
        s.execute(CLIENT, Op::DecideApproval, decision.clone(), now)
            .is_err()
    );
    for (field, wrong) in [
        ("operationId", "wrong-op"),
        ("id", "another-quote"),
        ("maxNanoUsd", "1800001"),
        ("decision", "reject"),
        ("decision", "approve"),
    ] {
        let mut modified = decision.clone();
        modified[field] = json!(wrong);
        assert!(
            s.execute(MANAGER, Op::DecideApproval, modified, now)
                .is_err()
        );
    }
    let mut missing = decision.clone();
    missing.as_object_mut().unwrap().remove("operationId");
    assert!(
        s.execute(MANAGER, Op::DecideApproval, missing, now)
            .is_err()
    );
    assert!(s.delivery_allowed(op(&accepted), now));
    let first = s
        .execute(MANAGER, Op::DecideApproval, decision.clone(), now)
        .unwrap();
    assert!(first.changed);
    assert_eq!(first.response["approval"], "withdrawn");
    assert_eq!(first.response["releasedNanoUsd"], "1800000");
    assert!(!s.delivery_allowed(op(&accepted), now));
    let mut s: Simulation = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    s.agent_limits = Some(policy(2_000_000, 1));
    s.queued_delivery = true;
    let retry = s
        .execute(MANAGER, Op::DecideApproval, decision, now + SEC)
        .unwrap();
    assert!(!retry.changed);
    assert_eq!(retry.response, first.response);
    assert_eq!(request(&mut s, CLIENT, create, input, now + SEC), accepted);
    assert_eq!(
        request(&mut s, MANAGER, Op::Approvals, json!({}), now + SEC)["queued"],
        json!([])
    );
    let usage = request(&mut s, CLIENT, Op::Usage, json!({}), now + SEC);
    assert_eq!(usage["heldNanoUsd"], "0");
    assert_eq!(usage["agentBudget"]["active"], 0);
    assert_eq!(usage["agentBudget"]["committedNanoUsd"], "0");
    assert_eq!(usage["items"][0]["state"], "cancelled");
    assert_eq!(usage["periods"], json!([]));
}

#[test]
fn an_unacknowledged_assignment_blocks_a_stale_manager_decision() {
    let mut s = queue();
    s.agent_approval = true;
    let q = reviewed(&mut s, CLIENT, vm(600));
    let first = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Create),
        confirm(&q, "withdraw-1"),
        NOW,
    );
    let direct = submit(&mut s, Order::Create, vm(600), "my-direct", NOW);
    let rows = request(&mut s, MANAGER, Op::Approvals, json!({}), NOW);
    assert_eq!(rows["queued"].as_array().unwrap().len(), 1);
    assert!(
        s.execute(MANAGER, Op::DecideApproval, withdrawal(&q, &direct), NOW)
            .is_err()
    );
    s.assigned.insert(op(&first).to_owned());
    let decision = withdrawal(&q, &first);
    assert_eq!(
        request(&mut s, MANAGER, Op::Approvals, json!({}), NOW)["queued"],
        json!([])
    );
    assert!(
        s.execute(MANAGER, Op::DecideApproval, decision.clone(), NOW)
            .is_err()
    );
    deliver(&mut s, &first, NOW + SEC);
    assert!(
        s.execute(MANAGER, Op::DecideApproval, decision, NOW + SEC)
            .is_err()
    );
    assert_eq!(s.funds(op(&first)).unwrap().unwrap().phase, "delivered");
}

#[test]
fn withdrawing_a_snapshot_never_starts_storage_or_changes_the_source() {
    let mut s = queue();
    s.agent_approval = true;
    let guest = submit(&mut s, Order::Create, vm(600), "source-01", NOW);
    deliver(&mut s, &guest, NOW);
    let intent =
        json!({"kind":"snapshot","gib":128,"seconds":600,"region":"test-1","sourceId":guest["id"]});
    let q = reviewed(&mut s, CLIENT, intent);
    let capture = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Snapshot),
        confirm(&q, "capture-order"),
        NOW,
    );
    let result = request(
        &mut s,
        MANAGER,
        Op::DecideApproval,
        withdrawal(&q, &capture),
        NOW + SEC,
    );
    assert_eq!(result["releasedNanoUsd"], q["totalNanoUsd"]);
    assert_eq!(s.funds(op(&capture)).unwrap().unwrap().phase, "cancelled");
    assert_eq!(s.funds(op(&guest)).unwrap().unwrap().phase, "delivered");
    assert!(
        !s.confirm_placement(
            op(&capture),
            capture["id"].as_str().unwrap(),
            NOW,
            NOW + SEC
        )
        .unwrap()
    );
}

fn deliver(s: &mut Simulation, r: &Value, at: i64) -> Value {
    assert!(s.delivery_allowed(op(r), at));
    assert!(
        s.confirm_placement(op(r), r["id"].as_str().unwrap(), at, at)
            .unwrap()
    );
    s.opened(op(r)).unwrap().1
}

#[test]
fn placement_time_is_independent_of_acceptance_confirmation_and_retries() {
    let mut s = queue();
    let vm = submit(&mut s, Order::Create, vm(600), "new-vm-01", NOW);
    let id = vm["id"].as_str().unwrap();
    let operation = op(&vm);
    assert!(s.opened(operation).is_err());
    assert!(s.confirm_placement(operation, "other", NOW, NOW).is_err());
    assert!(s.confirm_placement(operation, id, NOW - 1, NOW).is_err());
    assert!(
        s.confirm_placement(operation, id, NOW + 120 * SEC, NOW + 120 * SEC)
            .is_err()
    );
    let start = NOW + 30 * SEC;
    assert!(
        s.confirm_placement(operation, id, start, start - 1)
            .unwrap_err()
            .is_retryable()
    );
    let later = start + 61 * SEC;
    assert!(s.confirm_placement(operation, id, start, later).unwrap());
    let (due, _) = s.opened(operation).unwrap();
    assert_eq!(
        due.unix_timestamp_nanos(),
        i128::from(start + 600 * SEC) * 1000
    );
    let mut s: Simulation = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    assert!(!s.confirm_placement(operation, id, later, later).unwrap());
    assert!(!s.fail_placement(operation, later));
    let end = request(
        &mut s,
        MANAGER,
        Op::Stop(Kind::Vm),
        json!({"id":id,"requestKey":"stop-vm-01"}),
        later,
    );
    assert_eq!(end["billedSeconds"], 61);
    assert_eq!(end["accruedNanoUsd"], "183000");
    assert_eq!(end["releasedNanoUsd"], "1617000");
    assert_eq!(
        s.closed(operation, later).unwrap().unwrap()["at"],
        end["endedAt"]
    );
    assert!(s.closed(operation, later).unwrap().is_none());
}

#[test]
fn late_ack_after_expiry_opens_the_right_generation_across_month_end() {
    let mut s = queue();
    // 2027-01-31 23:59:50 UTC. Deliver at 23:59:59.5, confirm in February.
    let now = 1_801_439_990 * SEC;
    let a = submit(&mut s, Order::Create, vm(60), "first-001", now);
    let b = submit(
        &mut s,
        Order::Runner,
        json!({"kind":"runner","region":"test-1","size":"c4","seconds":60,"repository":"example/repo","jobRef":"attempt-1"}),
        "second-01",
        now,
    );
    assert_eq!(
        deliver(&mut s, &b, now + 5 * SEC)["operationId"],
        b["operationId"]
    );
    let late = now + 400 * SEC;
    let id = a["id"].as_str().unwrap();
    let start = now + 9 * SEC + SEC / 2;
    assert!(s.confirm_placement(op(&a), id, start, late).unwrap());
    assert_eq!(s.opened(op(&a)).unwrap().1["operationId"], a["operationId"]);
    let closed = s.closed(op(&a), late).unwrap().unwrap();
    assert_eq!(closed["billedSeconds"], 60);
    assert_eq!(closed["accruedNanoUsd"], "180000");
    let usage = request(&mut s, MANAGER, Op::Usage, json!({}), late);
    assert_eq!(usage["periods"][0]["month"], "2027-02");
    assert_eq!(usage["periods"][0]["vmNanoUsd"], "177000");
    assert_eq!(usage["periods"][1]["vmNanoUsd"], "3000");
}

#[test]
fn a_missed_cutoff_keeps_budget_until_reconciled_without_any_usage() {
    let mut s = queue();
    s.agent_limits = Some(policy(2_000_000, 1));
    let q = reviewed(&mut s, CLIENT, vm(600));
    let other = reviewed(&mut s, CLIENT, vm(60));
    let create = Op::Commit(Order::Create);
    let first = request(&mut s, CLIENT, create, confirm(&q, "waiting-01"), NOW);
    let op = op(&first);
    let cutoff = NOW + 120 * SEC;
    assert!(s.delivery_allowed(op, cutoff - 1));
    assert!(!s.delivery_allowed(op, cutoff));
    let usage = request(&mut s, CLIENT, Op::Usage, json!({}), cutoff);
    assert_eq!(usage["heldNanoUsd"], "1800000");
    assert_eq!(usage["accruedNanoUsd"], "0");
    assert_eq!(usage["periods"], json!([]));
    let next = confirm(&other, "waiting-02");
    assert!(s.execute(CLIENT, create, next.clone(), cutoff).is_err());
    assert!(s.fail_placement(op, cutoff));
    assert!(!s.fail_placement(op, cutoff));
    assert!(s.closed(op, cutoff).unwrap().is_none());
    let usage = request(&mut s, CLIENT, Op::Usage, json!({}), cutoff);
    assert_eq!(usage["heldNanoUsd"], "0");
    assert_eq!(usage["items"][0]["state"], "failed");
    assert_eq!(usage["items"][0]["releasedNanoUsd"], "1800000");
    assert!(usage["items"][0].get("startedAt").is_none());
    let second = request(&mut s, CLIENT, create, next, cutoff);
    s.agent_limits = Some(policy(3_000_000, 1));
    assert!(!s.delivery_allowed(second["operationId"].as_str().unwrap(), cutoff));
}

#[test]
fn cancelled_restart_retains_the_original_vm_and_a_new_generation_invalidates_a_capture() {
    let mut s = queue();
    let first = submit(&mut s, Order::Create, vm(60), "create-01", NOW);
    let start = json!({"kind":"vm","region":"test-1","operation":"start","size":"c4","seconds":60,"sourceId":first["id"]});
    let capture =
        json!({"kind":"snapshot","region":"test-1","gib":64,"seconds":10,"sourceId":first["id"]});
    assert!(s.execute(MANAGER, Op::Quote, capture.clone(), NOW).is_err());
    deliver(&mut s, &first, NOW);
    let at = NOW + 60 * SEC;
    let stale = submit(&mut s, Order::Snapshot, capture.clone(), "capture-1", at);
    let cancelled = submit(&mut s, Order::Start, start.clone(), "restart-1", at);
    let stop = request(
        &mut s,
        MANAGER,
        Op::Stop(Kind::Vm),
        json!({"id":first["id"],"requestKey":"cancel-001"}),
        at,
    );
    assert_eq!(stop["state"], "cancelled");
    assert_eq!(stop["operationId"], cancelled["operationId"]);
    let current = request(&mut s, MANAGER, Op::List(Kind::Vm), json!({}), at);
    assert_eq!(current["items"][0]["operationId"], first["operationId"]);
    assert!(s.delivery_allowed(op(&stale), at));
    let restart = submit(&mut s, Order::Start, start, "restart-2", at);
    deliver(&mut s, &restart, at);
    assert!(!s.delivery_allowed(op(&stale), at));
    assert!(s.fail_placement(op(&stale), at));
    let copy = submit(&mut s, Order::Snapshot, capture, "capture-2", at);
    assert_eq!(copy["heldNanoUsd"], "4480");
    let event = deliver(&mut s, &copy, at);
    assert_eq!(event["releasedNanoUsd"], "2240");
    let restore = json!({"kind":"vm","region":"test-1","operation":"restore","size":"c4","seconds":60,"sourceId":copy["id"]});
    let new_vm = submit(&mut s, Order::Restore, restore, "restore-1", at);
    assert!(s.delivery_allowed(op(&new_vm), at));
    assert!(!s.delivery_allowed(op(&new_vm), at + 10 * SEC));
    assert!(s.fail_placement(op(&new_vm), at + 10 * SEC));
}

#[test]
fn a_delivery_mode_change_requires_a_new_quote_and_review() {
    let mut s = queue();
    s.agent_approval = true;
    let q = reviewed(&mut s, CLIENT, vm(60));
    let first = request(
        &mut s,
        CLIENT,
        Op::Commit(Order::Create),
        confirm(&q, "queue-001"),
        NOW,
    );
    let second = reviewed(&mut s, CLIENT, vm(60));
    s.queued_delivery = false;
    assert!(!s.delivery_allowed(op(&first), NOW));
    assert!(
        s.execute(
            CLIENT,
            Op::Commit(Order::Create),
            confirm(&second, "queue-002"),
            NOW
        )
        .is_err()
    );
    let mut review =
        json!({"id":second["quoteId"],"decision":"approve","maxNanoUsd":second["totalNanoUsd"]});
    assert!(
        s.execute(MANAGER, Op::DecideApproval, review.clone(), NOW)
            .is_err()
    );
    review["decision"] = json!("reject");
    request(&mut s, MANAGER, Op::DecideApproval, review, NOW);
}
