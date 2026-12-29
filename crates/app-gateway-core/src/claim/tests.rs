use crate::{
    Answered, Decision, Event, Head, Need, Reply, StoreOp,
    testing::{self, APP, HOME},
};

const PATH: &str = "/.ever/claim";

fn post() -> Head {
    testing::head(
        "POST",
        HOME,
        PATH,
        &[
            ("origin", "https://apps.example.com"),
            ("content-type", "application/x-www-form-urlencoded"),
            ("accept", "text/html"),
        ],
    )
}

fn claim(head: Head) -> Event {
    Event::Claim {
        head,
        fingerprint: "test-fingerprint".into(),
    }
}

fn reply(decision: Decision) -> Reply {
    let Decision::Answer(reply) = decision else {
        panic!("expected a setup reply")
    };
    reply
}

#[test]
fn only_the_exact_home_can_show_the_setup_form_or_send_an_invitation() {
    let mut core = testing::core();
    let mut query = post();
    query.query = Some("unexpected".into());
    let mut missing = post();
    missing.fields.clear();
    let mut duplicate = post();
    duplicate
        .fields
        .push(("origin".into(), "https://apps.example.com".into()));
    let mut foreign = post();
    foreign
        .fields
        .push(("sec-fetch-site".into(), "cross-site".into()));
    for (head, status) in [
        (testing::head("GET", APP, PATH, &[]), 503),
        (testing::head("GET", HOME, "/", &[]), 503),
        (query, 503),
        (missing, 403),
        (duplicate, 403),
        (foreign, 403),
        // The home is known, but there is still no signed policy revision.
        (post(), 503),
    ] {
        let (asked, decision) = testing::run(&mut core, claim(head), 1000, testing::answer);
        assert!(asked.is_empty());
        assert_eq!(reply(decision).status, status);
    }
    let (_, decision) = testing::run(
        &mut core,
        claim(testing::head("GET", HOME, PATH, &[])),
        1000,
        testing::answer,
    );
    let form = reply(decision);
    assert_eq!(form.status, 200);
    assert!(form.body.contains("test-fingerprint"));
    assert!(form.body.contains("history.replaceState"));
    assert!(
        form.fields
            .iter()
            .any(|(name, value)| name == "Content-Security-Policy"
                && value.text().unwrap().contains("script-src 'sha256-"))
    );
}

#[test]
fn only_atomic_success_reveals_codes_and_a_home_cookie() {
    for (outcome, success) in [
        (Answered::Away, false),
        (Answered::Stale, false),
        (Answered::Done, true),
    ] {
        let mut core = testing::core();
        core.known.revision = 2;
        let (asked, decision) = testing::run(&mut core, claim(post()), 1000, |need| match need {
            Need::Body { .. } => {
                Answered::Body(Some(format!("invite={}", "a".repeat(118)).into_bytes()))
            }
            Need::Store { .. } => outcome.clone(),
            _ => panic!("unexpected setup operation"),
        });
        let Some(Need::Store {
            op: StoreOp::FirstClaim {
                revision, claim, ..
            },
            audit,
        }) = asked.last()
        else {
            panic!("expected an atomic setup operation")
        };
        assert_eq!(*revision, 2);
        assert_eq!(claim.offer, crate::text::sha256(&"a".repeat(118)));
        assert_eq!(
            audit.iter().map(|line| line.action).collect::<Vec<_>>(),
            ["sign_in", "admin.claim"]
        );
        let answer = reply(decision);
        assert_eq!(answer.status == 200, success);
        assert_eq!(answer.body.contains("href=\"/.ever/recover\""), success);
        assert_eq!(answer.body.contains("overflow-wrap:anywhere"), success);
        assert_eq!(
            answer.body.matches("<li><code>").count(),
            if success { 10 } else { 0 }
        );
        assert_eq!(
            answer
                .fields
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")),
            success
        );
        assert!(!answer.body.contains(&"a".repeat(118)));
        for (i, item) in answer.body.split("<li><code>").skip(1).enumerate() {
            let recovery = item.split_once("</code>").unwrap().0;
            assert_eq!(recovery.len(), 43);
            assert_eq!(claim.recovery[i], crate::text::sha256(recovery));
        }
    }
}
