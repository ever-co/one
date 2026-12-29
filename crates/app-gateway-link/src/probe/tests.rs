use super::{Cancel, LIFETIME, Outcome, Pending, ProbeHub, Receipt, link_body, oneshot};
use serde_json::json;
use std::sync::Arc;

fn receipt(id: String) -> Receipt {
    Receipt {
        id,
        result: Outcome::Response {
            status: 200,
            milliseconds: 3,
            body_sha256: "a".repeat(64),
        },
    }
}

#[tokio::test]
async fn only_the_issued_order_once_from_the_named_program_and_gateway() {
    let hub = ProbeHub::with_clock(Arc::new(|| 10));
    let token = "synthetic order";
    let id = link_body(token.as_bytes());
    let receipt = receipt(id.clone());
    let (reply, mut receive) = oneshot::channel();
    hub.pending().insert(
        id.clone(),
        Pending {
            gateway: "gtw_a".into(),
            program: "image".into(),
            expires: 10 + LIFETIME,
            token: Some(token.into()),
            reply,
        },
    );
    let program = json!("image");
    hub.accept("gtw_a", &program, receipt.clone());
    assert!(matches!(
        receive.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(hub.next("gtw_a").await, token);
    assert!(hub.pending().get(&id).is_some_and(|p| p.token.is_none()));
    hub.accept("gtw_b", &program, receipt.clone());
    hub.accept("gtw_a", &json!("another"), receipt.clone());
    let mut other = receipt.clone();
    other.id = link_body(b"other order");
    hub.accept("gtw_a", &program, other);
    assert!(matches!(
        receive.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    hub.accept("gtw_a", &program, receipt.clone());
    assert!(matches!(
        receive.try_recv(),
        Ok(Outcome::Response { status: 200, .. })
    ));
    hub.accept("gtw_a", &program, receipt);
    assert!(hub.pending().is_empty());
}

#[tokio::test]
async fn stale_and_cancelled_orders_cannot_be_accepted() {
    let hub = ProbeHub::with_clock(Arc::new(|| 10));
    let id = link_body(b"stale");
    let (reply, mut receive) = oneshot::channel();
    hub.pending().insert(
        id.clone(),
        Pending {
            gateway: "gtw_a".into(),
            program: "image".into(),
            expires: 10,
            token: None,
            reply,
        },
    );
    hub.accept("gtw_a", &json!("image"), receipt(id.clone()));
    assert!(matches!(
        receive.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    drop(Cancel {
        hub: &hub,
        id: id.clone(),
    });
    assert!(hub.pending().is_empty());
    assert!(matches!(
        receive.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
}

#[test]
fn report_shape_is_strict_and_content_free() {
    let id = link_body(b"order");
    assert!(receipt(id.clone()).valid());
    let mut value = json!(receipt(id));
    value["result"]["body"] = json!("private");
    assert!(serde_json::from_value::<Receipt>(value).is_err());
    for (status, milliseconds, hash) in [
        (302, 1, "a".repeat(64)),
        (101, 1, "a".repeat(64)),
        (200, 60_000, "a".repeat(64)),
        (200, 1, "body".into()),
    ] {
        let response = Receipt {
            id: link_body(b"order"),
            result: Outcome::Response {
                status,
                milliseconds,
                body_sha256: hash,
            },
        };
        assert!(!response.valid());
    }
}
