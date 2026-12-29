//! Shared constraints for each registered review kind.
#![allow(clippy::unwrap_used, reason = "assertion inputs")]

use ever_one_approvals_api::*;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde_json::{Value, json};
use std::sync::Arc;

struct Sample(&'static str);

impl ApprovalKind for Sample {
    fn id(&self) -> &'static str {
        self.0
    }
    fn review(&self, payload: &Value) -> Result<Rule, OneError> {
        if !payload["change"].is_object() {
            return Err(OneError::invalid("missing change"));
        }
        Ok(Rule {
            permission: "sample:review",
            title: "Check change".to_owned(),
            effect: Effect::Write,
            changes: true,
        })
    }
}

fn question(kind: &str) -> Question {
    Question {
        workspace: WorkspaceId::new(),
        environment: "env_sample".to_owned(),
        subject: "app_example".to_owned(),
        kind: kind.to_owned(),
        program: Some("prg_example".to_owned()),
        requester: Some(AccountId::new()),
        bound_to: format!("sha256:{}", "a".repeat(64)),
        payload: json!({"change":{"to":"members","from":"invited"}}),
        facts: json!({"preview":true}),
        claims: json!({}),
    }
}

#[test]
fn only_the_owner_can_register_and_only_valid_questions_have_rules() {
    let registry = ApprovalKinds::default();
    for kind in [
        "app.rights",
        "change_set",
        "tool.call",
        "tool.change",
        "key.target",
        "access.request",
        "workflow",
        "agent.hire",
        "agent.rights",
        "budget",
        "plan",
        "merge",
        "standing_rule",
        "memory.review",
        "tool_server.approve",
        "peer.task",
        "peer.result",
    ] {
        let q = question(kind);
        assert!(registry.review(&q).is_err());
        let observer = registry.bound("no-owner", &[]).unwrap();
        assert!(observer.register(Arc::new(Sample(kind))).is_err());
        assert!(observer.bound("owner", &["app.rights"]).is_err());
        registry.register(Arc::new(Sample(kind))).unwrap();
        assert_eq!(registry.review(&q).unwrap().permission, "sample:review");
        let mut bad = q.clone();
        bad.payload = json!({});
        assert!(registry.review(&bad).is_err());
        assert!(!Sample(kind).narrower(&q.payload, &bad.payload));
    }
    assert!(ApprovalRecords::default().get().is_err());
}

#[test]
fn review_and_release_have_distinct_pins() {
    let q = question("app.rights");
    let hash = q.hash().unwrap();
    let mut reordered = q.clone();
    reordered.payload = json!({"change":{"from":"invited","to":"members"}});
    assert_eq!(reordered.hash().unwrap(), hash);
    reordered.bound_to = format!("sha256:{}", "f".repeat(64));
    assert_eq!(reordered.hash().unwrap(), hash);
    for changed in [
        Question {
            subject: "app_other".into(),
            ..q.clone()
        },
        Question {
            kind: "tool.call".into(),
            ..q.clone()
        },
        Question {
            workspace: WorkspaceId::new(),
            ..q.clone()
        },
        Question {
            environment: "env_other".into(),
            ..q.clone()
        },
        Question {
            requester: None,
            ..q.clone()
        },
        Question {
            program: None,
            ..q.clone()
        },
        Question {
            payload: json!({"change":{}}),
            ..q.clone()
        },
        Question {
            claims: json!({"preview":true}),
            ..q.clone()
        },
        Question {
            facts: json!({"preview":false}),
            ..q.clone()
        },
    ] {
        assert_ne!(hash, changed.hash().unwrap());
    }
    for bad in [
        Question {
            kind: ENVIRONMENT.into(),
            ..q.clone()
        },
        Question {
            bound_to: "latest".into(),
            ..q.clone()
        },
        Question {
            program: None,
            requester: None,
            ..q.clone()
        },
        Question {
            environment: String::new(),
            ..q.clone()
        },
        Question {
            claims: json!({"text":"x".repeat(8192)}),
            ..q.clone()
        },
        Question {
            payload: json!({"text":"x".repeat(65536)}),
            ..q
        },
    ] {
        assert!(bad.hash().is_err());
    }
}
