use super::{Kind, MANAGER, NOW, Op, Order, SEC, Simulation, Value, confirm, json, request, vm};

fn admit(s: &mut Simulation, intent: Value, order: Order, key: &str, at: i64) -> (Value, String) {
    let q = request(s, MANAGER, Op::Quote, intent, at);
    let input = confirm(&q, key);
    let r = request(s, MANAGER, Op::Commit(order), input.clone(), at);
    let replay = s.execute(MANAGER, Op::Commit(order), input, at).unwrap();
    assert!(!replay.changed);
    assert_eq!(r, replay.response);
    (q, r["operationId"].as_str().unwrap().to_owned())
}

#[test]
fn retry_and_restart_bind_one_reservation_to_each_generation() {
    let mut s = Simulation::default();
    let (quote, first) = admit(&mut s, vm(600), Order::Create, "funded-vm", NOW);
    assert!(s.funding_book(Some(&first)).0.is_empty());
    s.opened(&first).unwrap();
    let row = s.funds(&first).unwrap().unwrap();
    assert_eq!(quote["quoteId"], row.quote_id);
    assert_eq!(row.phase, "delivered");
    assert_eq!(row.billed_seconds, None);
    assert_eq!(row.committed_nano_usd, 1_800_000);
    let id = row.resource_id.to_owned();
    let at = NOW + 60 * SEC + 1;
    let stop = json!({"id":id,"requestKey":"stop-once"});
    request(&mut s, MANAGER, Op::Stop(Kind::Vm), stop, at);
    assert!(s.closed(&first, at).unwrap().is_some());
    let mut s: Simulation = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
    assert!(s.closed(&first, at + SEC).unwrap().is_none());
    let again = json!({"kind":"vm","operation":"start","sourceId":id,"size":"c4",
                       "region":"test-1","seconds":600});
    let (_, second) = admit(&mut s, again, Order::Start, "start-new", at + SEC);
    s.opened(&second).unwrap();
    let (book, _) = s.funding_book(None);
    assert_eq!(book.len(), 2);
    let a = &book[first.as_str()];
    let b = &book[second.as_str()];
    assert_eq!(a.resource_id, b.resource_id);
    assert_ne!(a.quote_id, b.quote_id);
    assert_eq!(a.phase, "settled");
    assert_eq!(a.billed_seconds, Some(61));
    assert_eq!(a.committed_nano_usd, 183_000);
    assert_eq!(b.committed_nano_usd, 1_800_000);
    assert_eq!(b.phase, "delivered");
}

#[test]
fn failed_delivery_and_queued_cancellation_release_without_a_meter() {
    for cancel in [true, false] {
        let mut s = Simulation::default();
        s.queued_delivery = true;
        let (_, op) = admit(&mut s, vm(600), Order::Create, "before-start", NOW);
        let row = s.funds(&op).unwrap().unwrap();
        assert_eq!(row.phase, "reserved");
        assert_eq!(row.committed_nano_usd, row.maximum_nano_usd);
        if cancel {
            let input = json!({"id":row.resource_id,"requestKey":"cancel-now"});
            request(&mut s, MANAGER, Op::Stop(Kind::Vm), input, NOW);
        } else {
            assert!(s.fail_placement(&op, NOW + 120 * SEC));
        }
        let row = s.funds(&op).unwrap().unwrap();
        assert_eq!(row.phase, if cancel { "cancelled" } else { "failed" });
        assert_eq!(row.billed_seconds, Some(0));
        assert_eq!(row.committed_nano_usd, 0);
        assert!(s.closed(&op, NOW + 121 * SEC).unwrap().is_none());
    }
}

#[test]
fn snapshot_reserves_the_ceiling_until_confirmed_and_expires_once() {
    let mut s = Simulation::default();
    let (_, first) = admit(&mut s, vm(600), Order::Create, "snapshot-parent", NOW);
    s.opened(&first).unwrap();
    let source = s.funds(&first).unwrap().unwrap().resource_id;
    let intent =
        json!({"kind":"snapshot","gib":64,"seconds":600,"region":"test-1","sourceId":source});
    s.queued_delivery = true;
    let (_, op) = admit(&mut s, intent, Order::Snapshot, "capture-disk", NOW);
    let row = s.funds(&op).unwrap().unwrap();
    assert_eq!(row.committed_nano_usd, 268_800);
    let id = row.resource_id.to_owned();
    let start = NOW + 5 * SEC;
    // Confirmation after expiry must still use the recorded start.
    let later = start + 601 * SEC;
    assert!(s.confirm_placement(&op, &id, start, later).unwrap());
    s.opened(&op).unwrap();
    let row = s.funds(&op).unwrap().unwrap();
    assert_eq!(row.maximum_nano_usd, 268_800);
    assert_eq!(row.committed_nano_usd, 134_400);
    assert_eq!(row.rate_nano_usd, 224);
    assert!(s.closed(&op, later).unwrap().is_some());
    assert!(s.closed(&op, later).unwrap().is_none());
    let row = s.funds(&op).unwrap().unwrap();
    assert_eq!(row.billed_seconds, Some(600));
    assert_eq!(row.committed_nano_usd, 134_400);
}

#[test]
fn pre_migration_intervals_reduce_available_credit_without_fabricated_rows() {
    let mut s = Simulation::default();
    let (_, first) = admit(&mut s, vm(600), Order::Create, "legacy-01", NOW);
    s.opened(&first).unwrap();
    let mut journal = serde_json::to_value(s).unwrap();
    journal["leases"][0]
        .as_object_mut()
        .unwrap()
        .remove("quote_id");
    let mut s: Simulation = serde_json::from_value(journal).unwrap();
    assert!(s.funds(&first).unwrap().is_none());
    assert!(s.funds("not-an-order").is_err());
    let (book, budget) = s.funding_book(None);
    assert!(book.is_empty());
    assert_eq!(budget, 100_000_000_000 - 1_800_000);
    let list = request(&mut s, MANAGER, Op::List(Kind::Vm), json!({}), NOW);
    let stop = json!({"id":list["items"][0]["id"],"requestKey":"old-stop"});
    request(&mut s, MANAGER, Op::Stop(Kind::Vm), stop, NOW + SEC);
    s.closed(&first, NOW + SEC).unwrap();
    let (_, op) = admit(&mut s, vm(600), Order::Create, "new-funds", NOW + SEC);
    s.opened(&op).unwrap();
    let (book, budget) = s.funding_book(None);
    assert_eq!(book.len(), 1);
    assert_eq!(budget, 100_000_000_000 - 3000);
}
