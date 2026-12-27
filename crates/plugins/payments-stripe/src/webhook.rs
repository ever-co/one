//! Webhook verification and routing: pure functions over raw bytes (spec 001
//! D1; the HMAC is `ring`'s).
//!
//! ```text
//! Stripe-Signature: t=<unix seconds>,v1=<hex>[,v1=<hex>…][,v0=…]
//! expected = HMAC-SHA256(secret, "<t>.<raw body>")
//! accept iff ANY v1 == expected (constant time)  AND  |now − t| ≤ 300 s
//! ```
//!
//! Several `v1` values appear while a secret rotates; any match accepts. A delivery is a **hint**:
//! billing re-reads the subscription from Stripe rather than trusting the payload (R36).

use ever_one_core::{Currency, Money, OneError};
use ever_one_payments_api::{HintKind, ProviderEvent};
use serde_json::Value;
use time::OffsetDateTime;

/// How far a delivery's timestamp may sit from `now` (Stripe's recommendation).
pub const TOLERANCE_SECONDS: i64 = 300;

/// Verifies a `Stripe-Signature` header against the raw body.
///
/// # Errors
/// [`OneError::Invalid`] naming which check failed, never quoting the body or a signature.
pub fn verify_signature(
    secret: &str,
    header: Option<&str>,
    body: &[u8],
    now: OffsetDateTime,
) -> Result<(), OneError> {
    let header = header.ok_or_else(|| OneError::invalid("no Stripe-Signature header"))?;
    let mut timestamp: Option<i64> = None;
    let mut candidates: Vec<Vec<u8>> = Vec::new();
    for part in header.split(',') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        match key {
            "t" => {
                timestamp = Some(
                    value
                        .parse()
                        .map_err(|_| OneError::invalid("Stripe-Signature `t` is not a number"))?,
                );
            }
            "v1" => candidates.push(
                hex::decode(value)
                    .map_err(|_| OneError::invalid("Stripe-Signature `v1` is not hex"))?,
            ),
            // `v0` and anything Stripe adds later: ignored, as Stripe documents.
            _ => {}
        }
    }
    let timestamp = timestamp.ok_or_else(|| OneError::invalid("Stripe-Signature has no `t`"))?;
    if candidates.is_empty() {
        return Err(OneError::invalid("Stripe-Signature has no `v1`"));
    }
    // The age is checked first, so a replayed old delivery is refused for being old.
    let skew = (now.unix_timestamp() - timestamp).abs();
    if skew > TOLERANCE_SECONDS {
        return Err(OneError::invalid(format!(
            "Stripe-Signature timestamp is {skew}s from now (tolerance {TOLERANCE_SECONDS}s)"
        )));
    }
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut message = Vec::with_capacity(body.len() + 16);
    message.extend_from_slice(timestamp.to_string().as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);
    if candidates
        .iter()
        .any(|c| ring::hmac::verify(&key, &message, c).is_ok())
    {
        Ok(())
    } else {
        Err(OneError::invalid(
            "no Stripe-Signature `v1` matches this body",
        ))
    }
}

/// Signs a body the way Stripe does (tests only).
#[must_use]
pub fn sign_for_test(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let mut message = timestamp.to_string().into_bytes();
    message.push(b'.');
    message.extend_from_slice(body);
    format!(
        "t={timestamp},v1={}",
        hex::encode(ring::hmac::sign(&key, &message).as_ref())
    )
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// What a verified delivery is about.
///
/// # Errors
/// [`OneError::Invalid`] for a body that is not a Stripe event.
pub fn route(body: &[u8]) -> Result<ProviderEvent, OneError> {
    let event: Value =
        serde_json::from_slice(body).map_err(|_| OneError::invalid("the body is not JSON"))?;
    let (Some(id), Some(kind)) = (text(&event, "id"), text(&event, "type")) else {
        return Err(OneError::invalid("not a Stripe event (no id or type)"));
    };
    let object = event
        .get("data")
        .and_then(|d| d.get("object"))
        .cloned()
        .unwrap_or(Value::Null);
    let Some(customer) = text(&object, "customer") else {
        return Ok(ProviderEvent::Ignored);
    };
    let hint = match kind {
        "customer.subscription.created"
        | "customer.subscription.updated"
        | "customer.subscription.deleted"
        | "customer.subscription.paused"
        | "customer.subscription.resumed"
        | "invoice.paid"
        | "invoice.payment_succeeded"
        | "invoice.payment_failed" => HintKind::Subscription,
        "customer.subscription.trial_will_end" => HintKind::TrialEnding,
        "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
            match text(&object, "mode") {
                Some("subscription") => HintKind::Subscription,
                Some("payment")
                    if object
                        .get("metadata")
                        .and_then(|m| text(m, "kind"))
                        .is_some_and(|k| k == "top_up")
                        && text(&object, "payment_status") == Some("paid") =>
                {
                    let Some(session) = text(&object, "id") else {
                        return Ok(ProviderEvent::Ignored);
                    };
                    HintKind::TopUp {
                        session: session.to_owned(),
                        amount: Money::from_minor(
                            object
                                .get("amount_total")
                                .and_then(Value::as_i64)
                                .unwrap_or(0),
                            Currency::Usd,
                        ),
                    }
                }
                _ => return Ok(ProviderEvent::Ignored),
            }
        }
        _ => return Ok(ProviderEvent::Ignored),
    };
    Ok(ProviderEvent::Hint {
        id: id.to_owned(),
        customer: customer.to_owned(),
        kind: hint,
    })
}

#[cfg(test)]
mod tests {
    use ever_one_core::{Currency, Money};
    use ever_one_payments_api::{HintKind, ProviderEvent};
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{route, sign_for_test, verify_signature};

    #[test]
    fn signatures_verify_rotate_and_expire() {
        let now = OffsetDateTime::now_utc();
        let t = now.unix_timestamp();
        let body = br#"{"id":"evt_1"}"#;
        let header = sign_for_test("whsec_a", t, body);
        assert!(verify_signature("whsec_a", Some(&header), body, now).is_ok());
        assert!(verify_signature("whsec_b", Some(&header), body, now).is_err());
        assert!(verify_signature("whsec_a", Some(&header), b"{}", now).is_err());
        // Rotation: a second v1 for the new secret.
        let other = sign_for_test("whsec_b", t, body);
        let both = format!("{header},v1={}", other.split("v1=").nth(1).unwrap());
        assert!(verify_signature("whsec_b", Some(&both), body, now).is_ok());
        // Too old.
        let old = sign_for_test("whsec_a", t - 301, body);
        let e = verify_signature("whsec_a", Some(&old), body, now).unwrap_err();
        assert!(e.to_string().contains("tolerance"));
        assert!(verify_signature("whsec_a", None, body, now).is_err());
        assert!(verify_signature("whsec_a", Some("t=1,v1=zz"), body, now).is_err());
    }

    #[test]
    fn deliveries_route_to_hints() {
        let sub = json!({ "id": "evt_s", "type": "customer.subscription.updated",
                          "data": { "object": { "id": "sub_1", "customer": "cus_1" } } });
        assert_eq!(
            route(sub.to_string().as_bytes()).unwrap(),
            ProviderEvent::Hint {
                id: "evt_s".into(),
                customer: "cus_1".into(),
                kind: HintKind::Subscription
            }
        );
        let top_up = json!({ "id": "evt_t", "type": "checkout.session.completed",
            "data": { "object": { "id": "cs_1", "customer": "cus_1", "mode": "payment",
                "payment_status": "paid", "amount_total": 2500,
                "metadata": { "kind": "top_up" } } } });
        assert_eq!(
            route(top_up.to_string().as_bytes()).unwrap(),
            ProviderEvent::Hint {
                id: "evt_t".into(),
                customer: "cus_1".into(),
                kind: HintKind::TopUp {
                    session: "cs_1".into(),
                    amount: Money::from_minor(2500, Currency::Usd)
                }
            }
        );
        let unpaid = json!({ "id": "evt_u", "type": "checkout.session.completed",
            "data": { "object": { "id": "cs_2", "customer": "cus_1", "mode": "payment",
                "payment_status": "unpaid", "amount_total": 2500,
                "metadata": { "kind": "top_up" } } } });
        assert_eq!(
            route(unpaid.to_string().as_bytes()).unwrap(),
            ProviderEvent::Ignored
        );
        let other = json!({ "id": "evt_o", "type": "charge.refunded",
                            "data": { "object": { "customer": "cus_1" } } });
        assert_eq!(
            route(other.to_string().as_bytes()).unwrap(),
            ProviderEvent::Ignored
        );
        assert!(route(b"nope").is_err());
    }
}
