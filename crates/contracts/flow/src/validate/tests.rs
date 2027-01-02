//! A-H61-1: every problem code on a document that has it, with its corrected twin (the base
//! document) as the control.

#![allow(
    clippy::semicolon_if_nothing_returned,
    clippy::too_many_lines,
    reason = "one-line mutations as cases; the kinds of the fixture are one table"
)]

use std::sync::Arc;

use ever_one_core::WorkspaceId;
use serde_json::{Value, json};

use super::{Kinds, Problem, SaveContext, structure, validate};
use crate::doc::from_value;
use crate::step::{FlowSteps, OnRule, Output, Runner, StepKindSpec, ValueKind};
use crate::testing::{ScriptedStep, ScriptedTrigger, TestEnv};
use crate::trigger::{FlowTriggers, TriggerKindSpec, TriggerSource};

fn kinds() -> Kinds {
    let steps = FlowSteps::new();
    let code = || Runner::Code(Arc::new(ScriptedStep::new()));
    let resource = OnRule::Resource(&[]);
    for spec in [
        StepKindSpec {
            on: resource,
            permission: "backups:run",
            inputs: || {
                json!({ "type": "object", "additionalProperties": false,
                        "properties": { "scope": { "enum": ["databases", "files"] } } })
            },
            outputs: &[Output {
                name: "backup",
                kind: ValueKind::String,
                description: "",
            }],
            ..StepKindSpec::new("backup", "backups", "Back up")
        },
        StepKindSpec {
            on: resource,
            permission: "deployments:deploy",
            inputs: || {
                json!({ "type": "object", "additionalProperties": false,
                        "properties": { "commit": { "type": "string" } } })
            },
            outputs: &[
                Output {
                    name: "address",
                    kind: ValueKind::String,
                    description: "",
                },
                Output {
                    name: "release",
                    kind: ValueKind::String,
                    description: "",
                },
            ],
            commits: &["/commit"],
            ..StepKindSpec::new("deploy", "deployments", "Deploy")
        },
        StepKindSpec {
            inputs: || {
                json!({ "type": "object", "additionalProperties": false, "required": ["url"],
                        "properties": { "url": { "type": "string", "format": "uri" },
                                        "for": { "type": "string" } } })
            },
            outputs: &[Output {
                name: "status",
                kind: ValueKind::Number,
                description: "",
            }],
            lasts: &["/for"],
            ..StepKindSpec::new("check", "flow-steps-core", "Check")
        },
        StepKindSpec {
            on: resource,
            permission: "deployments:deploy",
            inputs: || {
                json!({ "type": "object", "additionalProperties": false,
                        "properties": { "data": { "type": "boolean" } } })
            },
            ..StepKindSpec::new("rollback", "deployments", "Roll back")
        },
        StepKindSpec {
            inputs: || {
                json!({ "type": "object", "additionalProperties": false,
                        "properties": { "to": { "type": "string" }, "title": { "type": "string" } } })
            },
            ..StepKindSpec::new("notify", "flow-steps-core", "Notify")
        },
        StepKindSpec {
            branches: true,
            inputs: || json!({ "type": "object" }),
            ..StepKindSpec::new("if", "flows", "If")
        },
        StepKindSpec {
            hosts: &["/url"],
            inputs: || json!({ "type": "object", "properties": { "url": { "type": "string" } } }),
            // As production's (flow-steps-core): the one kind here with a short longest timeout.
            timeout: std::time::Duration::from_mins(1),
            max_timeout: std::time::Duration::from_mins(10),
            ..StepKindSpec::new("http_request", "flow-steps-core", "Call an address")
        },
    ] {
        assert!(steps.register(spec, code()).taken());
    }
    let triggers = FlowTriggers::new();
    let push = TriggerKindSpec {
        source: TriggerSource::Event {
            types: &["source.changed"],
        },
        fields: &[
            Output {
                name: "commit",
                kind: ValueKind::String,
                description: "",
            },
            Output {
                name: "branch",
                kind: ValueKind::String,
                description: "",
            },
        ],
        filter: || {
            json!({ "type": "object", "additionalProperties": false,
                    "properties": { "resource": { "type": "string" }, "branch": { "type": "string" } } })
        },
        holdable: true,
        ..TriggerKindSpec::new("push", "sources", "A push")
    };
    assert!(
        triggers
            .register(push, Some(Arc::new(ScriptedTrigger::new())))
            .taken()
    );
    assert!(
        triggers
            .register(TriggerKindSpec::new("manual", "flows", "By hand"), None)
            .taken()
    );
    let hook = TriggerKindSpec {
        source: TriggerSource::Webhook,
        fields: &[
            Output {
                name: "body",
                kind: ValueKind::Object,
                description: "",
            },
            Output {
                name: "delivery",
                kind: ValueKind::String,
                description: "",
            },
        ],
        ..TriggerKindSpec::new("hook", "flows", "A webhook")
    };
    assert!(triggers.register(hook, None).taken());
    Kinds::new(steps, triggers)
}

fn base() -> Value {
    json!({
        "schema": "ever-flow/v1",
        "name": "Deploy main safely",
        "inputs": {
            "app": { "type": "resource", "required": true },
            "count": { "type": "number", "default": 2 }
        },
        "settings": { "hosts": ["hooks.example.org"] },
        "triggers": [ { "kind": "push", "filter": { "resource": "{{inputs.app}}", "branch": "main" },
                        "debounce": "30s", "hold": "release" } ],
        "steps": {
            "backup": { "kind": "backup", "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } },
            "deploy": { "kind": "deploy", "on": { "resource": "{{inputs.app}}" },
                        "with": { "commit": "{{trigger.commit}}" }, "retry": { "attempts": 2, "backoff": "30s" } },
            "check": { "kind": "check", "with": { "url": "{{steps.deploy.address}}", "for": "2m" } },
            "undo": { "kind": "rollback", "on": { "resource": "{{inputs.app}}" }, "with": { "data": true } },
            "tell": { "kind": "notify", "with": { "to": "saver", "title": "Rolled back {{trigger.commit}} of {{workspace.name}}" } },
            "hook": { "kind": "http_request", "with": { "url": "https://hooks.example.org/deployed/{{steps.deploy.release}}" } }
        },
        "edges": [
            { "from": "backup", "to": "deploy", "when": "success" },
            { "from": "deploy", "to": "check", "when": "success" },
            { "from": "check", "to": "undo", "when": "failure" },
            { "from": "undo", "to": "tell", "when": "always" },
            { "from": "check", "to": "hook", "when": "success" }
        ]
    })
}

fn everyone(_: &str) -> bool {
    true
}

fn problems_with(value: &Value, may: &(dyn Fn(&str) -> bool + Send + Sync)) -> Vec<Problem> {
    match from_value(value) {
        Err(problems) => problems,
        Ok(doc) => structure(&doc, &kinds(), may),
    }
}

fn problems(value: &Value) -> Vec<Problem> {
    problems_with(value, &everyone)
}

fn edges(doc: &mut Value) -> &mut Vec<Value> {
    doc["edges"].as_array_mut().unwrap()
}

#[test]
fn the_base_document_is_valid() {
    let found = problems(&base());
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
#[allow(clippy::too_many_lines, reason = "one case per problem code")]
fn every_problem_code_fails_its_fixture_and_its_corrected_twin_passes() {
    type Case = (&'static str, &'static str, fn(&mut Value));
    let cases: &[Case] = &[
        ("schema", "/steps/deploy", |d| {
            d["steps"]["deploy"]["surprise"] = json!(1)
        }),
        ("schema", "/steps/deploy/retry/attempts", |d| {
            d["steps"]["deploy"]["retry"]["attempts"] = json!(1.5);
        }),
        ("schema", "/inputs/count/default", |d| {
            d["inputs"]["count"]["default"] = json!("two")
        }),
        ("limits.size", "", |d| {
            d["steps"]["tell"]["with"]["title"] = json!("x ".repeat(140 * 1024));
        }),
        ("limits.steps", "/steps", |d| {
            for i in 0..50 {
                d["steps"][format!("extra_{i}")] = json!({ "kind": "notify" });
            }
        }),
        ("limits.triggers", "/triggers", |d| {
            let one = d["triggers"][0].clone();
            d["triggers"] = json!(vec![one; 11]);
        }),
        ("limits.edges", "/edges", |d| {
            let one = d["edges"][0].clone();
            edges(d).extend(std::iter::repeat_n(one, 200));
        }),
        ("limits.inputs", "/inputs", |d| {
            for i in 0..30 {
                d["inputs"][format!("extra_{i}")] = json!({ "type": "string" });
            }
        }),
        ("limits.name", "/name", |d| {
            d["name"] = json!("n".repeat(121))
        }),
        ("limits.id", "/steps/Tell-Again", |d| {
            d["steps"]["Tell-Again"] = json!({ "kind": "notify" });
            edges(d).push(json!({ "from": "tell", "to": "Tell-Again", "when": "success" }));
        }),
        ("limits.retry", "/steps/deploy/retry/attempts", |d| {
            d["steps"]["deploy"]["retry"]["attempts"] = json!(6);
        }),
        ("limits.timeout", "/settings/timeout", |d| {
            d["settings"]["timeout"] = json!("8d")
        }),
        // A step's timeout covers what it lasts; what it lasts fits its kind and the run.
        ("limits.timeout", "/steps/check/timeout", |d| {
            d["steps"]["check"]["timeout"] = json!("1m")
        }),
        ("limits.timeout", "/steps/check/with/for", |d| {
            d["steps"]["check"]["with"]["for"] = json!("25h")
        }),
        ("limits.timeout", "/steps/check/with/for", |d| {
            d["settings"]["timeout"] = json!("1h");
            d["steps"]["check"]["with"]["for"] = json!("2h");
        }),
        // A back-off past a week would wait past any run.
        ("limits.retry", "/steps/deploy/retry/backoff", |d| {
            d["steps"]["deploy"]["retry"]["backoff"] = json!("200000d")
        }),
        // A debounce gathers a burst; past a day it would swallow events up to the deadline of the
        // program that fires its bucket.
        ("limits.debounce", "/triggers/0/debounce", |d| {
            d["triggers"][0]["debounce"] = json!("2d")
        }),
        ("entry.count", "/steps", |d| {
            edges(d).remove(0);
        }),
        ("cycle", "/edges/5", |d| {
            edges(d).push(json!({ "from": "tell", "to": "deploy", "when": "success" }));
        }),
        ("unreachable", "/steps/loop_a", |d| {
            d["steps"]["loop_a"] = json!({ "kind": "notify" });
            d["steps"]["loop_b"] = json!({ "kind": "notify" });
            edges(d).push(json!({ "from": "loop_a", "to": "loop_b", "when": "success" }));
            edges(d).push(json!({ "from": "loop_b", "to": "loop_a", "when": "success" }));
        }),
        ("edge.unknown_step", "/edges/5/from", |d| {
            edges(d).push(json!({ "from": "ghost", "to": "tell", "when": "success" }));
        }),
        ("edge.when", "/edges/1/when", |d| {
            d["edges"][1]["when"] = json!("true")
        }),
        ("edge.duplicate", "/edges/5", |d| {
            let one = d["edges"][0].clone();
            edges(d).push(one);
        }),
        ("kind.unknown", "/steps/tell/kind", |d| {
            d["steps"]["tell"]["kind"] = json!("teleport")
        }),
        ("trigger.unknown", "/triggers/0/kind", |d| {
            d["triggers"][0]["kind"] = json!("comet")
        }),
        ("trigger.filter", "/triggers/0/filter", |d| {
            d["triggers"][0]["filter"]["color"] = json!("red");
        }),
        ("with.schema", "/steps/backup/with", |d| {
            d["steps"]["backup"]["with"]["scope"] = json!("everything");
        }),
        ("with.schema", "/steps/deploy/with/commit", |d| {
            d["steps"]["deploy"]["with"]["commit"] = json!("{{inputs.count}}");
        }),
        ("on.required", "/steps/deploy/on", |d| {
            d["steps"]["deploy"].as_object_mut().unwrap().remove("on");
        }),
        ("on.kind", "/steps/deploy/on", |d| {
            d["steps"]["deploy"]["on"] = json!({ "node": "node_1" })
        }),
        ("on.kind", "/steps/tell/on", |d| {
            d["steps"]["tell"]["on"] = json!({ "resource": "res_1" })
        }),
        // A target never comes from what a webhook's caller sends.
        ("on.untrusted", "/steps/deploy/on", |d| {
            d["triggers"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "kind": "hook" }));
            d["steps"]["deploy"]["on"]["resource"] = json!("{{trigger.delivery}}");
        }),
        ("placeholder.unresolved", "/steps/check/with/url", |d| {
            d["steps"]["check"]["with"]["url"] = json!("{{steps.undo.address}}");
        }),
        ("placeholder.unresolved", "/steps/tell/with/title", |d| {
            d["steps"]["tell"]["with"]["title"] = json!("{{ inputs.nope }}");
        }),
        ("placeholder.unresolved", "/triggers/0/filter/branch", |d| {
            d["triggers"][0]["filter"]["branch"] = json!("{{steps.deploy.release}}");
        }),
        ("placeholder.unresolved", "/steps/deploy/with/commit", |d| {
            d["triggers"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "kind": "manual" }));
        }),
        ("placeholder.unresolved", "/steps/tell/with/to", |d| {
            d["steps"]["tell"]["with"]["to"] = json!("{{ secrets.x }}");
        }),
        ("secret.value", "/steps/tell/with/title", |d| {
            d["steps"]["tell"]["with"]["title"] = json!("token sk_live_4eC39HqLyjWDarjtT1zdp7dc");
        }),
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] = json!("https://elsewhere.example.com/x");
        }),
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] = json!("https://{{trigger.branch}}.example.org/x");
        }),
        // A placeholder in the user part moves the host at run time (`evil.example/x@hooks…`).
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] =
                json!("https://{{trigger.branch}}@hooks.example.org/x");
        }),
        // A backslash is a `/` to URL readers: the host would be `evil.example`.
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] = json!("https://evil.example\\@hooks.example.org/");
        }),
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] = json!("https://user@hooks.example.org/x");
        }),
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] = json!("ftp://hooks.example.org/x");
        }),
        // A declared host allows its scheme's port only.
        ("host.undeclared", "/steps/hook/with/url", |d| {
            d["steps"]["hook"]["with"]["url"] = json!("https://hooks.example.org:8443/x");
        }),
        ("schema", "/settings/hosts/1", |d| {
            d["settings"]["hosts"] = json!(["hooks.example.org", "hooks.example.org:99999"]);
        }),
        // A key is never a placeholder or a variable reference.
        ("schema", "/steps/hook/with/${{ secrets.K }}", |d| {
            d["steps"]["hook"]["with"]["${{ secrets.K }}"] = json!("v");
        }),
    ];
    for (code, path, mutate) in cases {
        let mut doc = base();
        mutate(&mut doc);
        let found = problems(&doc);
        assert!(
            found.iter().any(|p| p.code == *code && p.path == *path),
            "{code} at {path}: got {found:#?}"
        );
    }
    // The twin of every case is the base document, which has no problem at all.
    assert_eq!(problems(&base()), [] as [crate::validate::Problem; 0]);
}

/// Nit 2 of the second review: a `settings.hosts` entry that names its scheme's own port
/// (`hooks.example.org:443`) allows the address that leaves it out, as the bare host does; it used
/// to match only `http://hooks.example.org:443/`. Control: any other port allows that port only,
/// and the bare host its scheme's own.
#[test]
fn a_declared_port_that_is_the_schemes_own_matches_the_address_without_it() {
    let undeclared = |entry: &str, url: &str| {
        let mut doc = base();
        doc["settings"]["hosts"] = json!([entry]);
        doc["steps"]["hook"]["with"]["url"] = json!(url);
        problems(&doc)
            .into_iter()
            .filter(|p| p.code == "host.undeclared")
            .count()
    };
    for (entry, url) in [
        (
            "hooks.example.org:443",
            "https://hooks.example.org/deployed",
        ),
        (
            "hooks.example.org:443",
            "https://hooks.example.org:443/deployed",
        ),
        ("hooks.example.org:80", "http://hooks.example.org/deployed"),
        (
            "hooks.example.org:443",
            "http://hooks.example.org:443/deployed",
        ),
        (
            "hooks.example.org",
            "https://hooks.example.org:443/deployed",
        ),
    ] {
        assert_eq!(undeclared(entry, url), 0, "{entry} for {url}");
    }
    for (entry, url) in [
        (
            "hooks.example.org:8443",
            "https://hooks.example.org/deployed",
        ),
        (
            "hooks.example.org:443",
            "https://hooks.example.org:8443/deployed",
        ),
        ("hooks.example.org:80", "https://hooks.example.org/deployed"),
        (
            "hooks.example.org",
            "https://hooks.example.org:8443/deployed",
        ),
        ("hooks.example.org", "http://hooks.example.org:443/deployed"),
        (
            "other.example.org:443",
            "https://hooks.example.org/deployed",
        ),
    ] {
        assert_eq!(undeclared(entry, url), 1, "{entry} for {url}");
    }
}

#[test]
fn the_saver_needs_every_steps_permission() {
    // A-H61-6, save half: a person without `backups:run` cannot save a backup step.
    let without = |permission: &str| permission != "backups:run";
    let found = problems_with(&base(), &without);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].code, "permission.missing");
    assert_eq!(found[0].path, "/steps/backup");
    assert_eq!(found[0].step.as_deref(), Some("backup"));
    // Control: someone who holds it (an admin) saves it.
    assert_eq!(
        problems_with(&base(), &everyone),
        [] as [crate::validate::Problem; 0]
    );
}

#[test]
fn an_unknown_kind_names_the_plugin_it_needs() {
    let mut doc = base();
    doc["steps"]["tell"]["kind"] = json!("restore");
    let found = problems(&doc);
    let unknown = found.iter().find(|p| p.code == "kind.unknown").unwrap();
    assert!(
        unknown.message.contains("needs plugin backups"),
        "{}",
        unknown.message
    );
    doc["steps"]["tell"]["kind"] = json!("teleport");
    let found = problems(&doc);
    let unknown = found.iter().find(|p| p.code == "kind.unknown").unwrap();
    assert!(
        unknown.message.contains("no plugin provides"),
        "{}",
        unknown.message
    );
}

#[test]
fn identifiers_and_commit_ids_are_not_secrets() {
    let mut doc = base();
    doc["steps"]["deploy"]["with"]["commit"] = json!("9fceb02d0ae598e95dc970b74767f19372d61af8");
    doc["steps"]["tell"]["with"]["to"] = json!("acc_01J9ZQ8XW3V5T7Y2K4M6N8P0RS");
    let found = problems(&doc);
    assert!(found.iter().all(|p| p.code != "secret.value"), "{found:#?}");
    // A SHA-256 commit id (64) passes too; hexadecimal of another length (a key) does not.
    let sha256 = "9fceb02d0ae598e95dc970b74767f19372d61af89fceb02d0ae598e95dc970b7";
    doc["steps"]["deploy"]["with"]["commit"] = json!(sha256);
    assert!(problems(&doc).iter().all(|p| p.code != "secret.value"));
    doc["steps"]["deploy"]["with"]["commit"] = json!(&sha256[..50]);
    assert!(
        problems(&doc)
            .iter()
            .any(|p| p.code == "secret.value" && p.path == "/steps/deploy/with/commit")
    );
    doc["steps"]["deploy"]["with"]["commit"] = json!("9fceb02d0ae598e95dc970b74767f19372d61af8");
    // Control: a credential-looking value in the same place is refused.
    doc["steps"]["tell"]["with"]["to"] = json!("ghp_aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z");
    assert!(problems(&doc).iter().any(|p| p.code == "secret.value"));
    // A variable reference passes through untouched and is not a secret either.
    doc["steps"]["tell"]["with"]["to"] = json!("${{ secrets.HOOK_TOKEN }}");
    assert_eq!(problems(&doc), [] as [crate::validate::Problem; 0]);
}

/// Most plugins write the ULID of their ids in lower case (`tgt_01j…`, as the compute plugin makes
/// a target's id, the place `discovery.sources` lists), and such an id is no secret, in a trigger's
/// filter (a discovery trigger's `place`) as anywhere. Control: a ULID in mixed case is no id, and
/// a credential in the same field is still refused.
#[test]
fn an_id_with_a_lower_case_ulid_is_not_a_secret() {
    let refused = |text: &str| {
        let mut doc = base();
        doc["triggers"][0]["filter"]["resource"] = json!(text);
        problems(&doc)
            .iter()
            .any(|p| p.code == "secret.value" && p.path == "/triggers/0/filter/resource")
    };
    // Made as the platform makes a place's id.
    for _ in 0..20 {
        let place = format!("tgt_{}", ulid::Ulid::new().to_string().to_lowercase());
        assert!(!refused(&place), "{place}");
    }
    assert!(
        !refused(&format!("tgt_{}", ulid::Ulid::new())),
        "upper case"
    );
    let mut doc = base();
    doc["steps"]["tell"]["with"]["title"] = json!("Restarted tgt_01kbx9w3r8q2v6t4m1n0p5k7az");
    assert!(problems(&doc).is_empty(), "in a step's text too");
    // Control: neither case alone, or a credential.
    assert!(refused("tgt_01KbX9w3R8q2V6t4M1n0P5k7Az"));
    assert!(refused("ghp_aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z"));
}

/// An id's ULID starts with 0 to 7 (26 characters of base 32 hold 130 bits, a ULID 128), so 26
/// characters that start higher are no ULID; and a credential's prefix before an id-shaped tail
/// (`whsec_`, the platform's own `osrv_` and `odh_`) makes a credential, not an id. Control: the
/// platform's ids still pass, up to a first `7`, in either case.
#[test]
fn an_id_starts_its_ulid_with_0_to_7_and_never_with_a_credential_prefix() {
    let refused = |text: &str| {
        let mut doc = base();
        doc["triggers"][0]["filter"]["resource"] = json!(text);
        problems(&doc)
            .iter()
            .any(|p| p.code == "secret.value" && p.path == "/triggers/0/filter/resource")
    };
    let lower = "01kbx9w3r8q2v6t4m1n0p5k7az";
    let upper = lower.to_uppercase();
    for id in [
        format!("tgt_{lower}"),
        format!("tgt_7{}", &lower[1..]),
        format!("res_{upper}"),
        format!("res_7{}", &upper[1..]),
        upper.clone(),
    ] {
        assert!(!refused(&id), "control: {id}");
    }
    // Past 7: a digit or a letter, in either case, after a prefix or bare.
    for first in ["8", "9", "a", "z"] {
        let token = format!("tgt_{first}{}", &lower[1..]);
        assert!(refused(&token), "{token}");
    }
    for first in ["8", "9", "A", "Z"] {
        let token = format!("res_{first}{}", &upper[1..]);
        assert!(refused(&token), "{token}");
        let bare = format!("{first}{}", &upper[1..]);
        assert!(refused(&bare), "{bare}");
    }
    // A credential's prefix, a common service's or the platform's own, before an id's shape.
    for token in [
        format!("whsec_{lower}"),
        format!("whsec_{upper}"),
        format!("osrv_{lower}"),
        format!("odh_{upper}"),
    ] {
        assert!(refused(&token), "{token}");
        let mut doc = base();
        doc["steps"]["tell"]["with"]["title"] = json!(format!("Signed with {token}"));
        let found = problems(&doc);
        assert!(
            found
                .iter()
                .any(|p| p.code == "secret.value" && p.message.contains("a credential prefix")),
            "{token}: {found:#?}"
        );
    }
}

/// A long hexadecimal string outside a commit field is a key (16 or 32 random bytes in
/// hexadecimal), even at a commit id's length (control: an abbreviated commit id passes anywhere, a
/// full one in a commit field).
#[test]
fn a_hexadecimal_key_outside_a_commit_field_is_a_secret() {
    let refused = |text: &str| {
        let mut doc = base();
        doc["steps"]["tell"]["with"]["title"] = json!(text);
        problems(&doc)
            .iter()
            .any(|p| p.code == "secret.value" && p.path == "/steps/tell/with/title")
    };
    // 16, 20 (a commit id's length) and 32 random bytes in hexadecimal.
    assert!(refused("token 4f9c2a7e1b3d5f6a8c0e2b4d6f8a1c3e"));
    assert!(refused("token 9fceb02d0ae598e95dc970b74767f19372d61af8"));
    assert!(refused(
        "token 7d3f9a1c5e8b2d4f6a0c3e5b7d9f1a2c4e6b8d0f2a4c6e8b0d2f4a6c8e0b2d4f"
    ));
    // Control: an abbreviated commit id in a title, a full one in a commit field.
    assert!(!refused("deployed 9fceb02d0ae5"));
    let mut doc = base();
    doc["steps"]["deploy"]["with"]["commit"] = json!("9fceb02d0ae598e95dc970b74767f19372d61af8");
    assert_eq!(problems(&doc), [] as [crate::validate::Problem; 0]);
}

/// Nit 1 of the second review: a full commit id passes only in a field the step kind's spec marks
/// as a commit, never because a key inside a free-form map is named like one (`sha`, `commit`,
/// `revision`, `…_sha`, `…_commit`). Control: the deploy kind's `with.commit` keeps a full one.
#[test]
fn a_commit_field_is_the_kinds_never_a_keys_name() {
    let full = "9fceb02d0ae598e95dc970b74767f19372d61af8";
    let refused = |doc: &Value, at: &str| {
        problems(doc)
            .iter()
            .any(|p| p.code == "secret.value" && p.path == at)
    };
    for key in ["sha", "commit", "revision", "x_sha", "build_commit"] {
        let mut doc = base();
        doc["steps"]["hook"]["with"]["headers"] = json!({ key: full });
        let at = format!("/steps/hook/with/headers/{key}");
        assert!(refused(&doc, &at), "{at}");
    }
    // A field named like the deploy kind's, on a kind that marks none, is free-form too.
    let mut doc = base();
    doc["steps"]["hook"]["with"]["commit"] = json!(full);
    assert!(refused(&doc, "/steps/hook/with/commit"));
    // Control: the deploy kind marks `with.commit`, where a full commit id passes.
    let mut doc = base();
    doc["steps"]["deploy"]["with"]["commit"] = json!(full);
    assert_eq!(problems(&doc), [] as [crate::validate::Problem; 0]);
}

#[test]
fn true_and_false_edges_come_from_a_branching_step_only() {
    let mut doc = base();
    doc["steps"]["gate"] = json!({ "kind": "if", "with": { "condition": { "all": [] } } });
    // `deploy` → gate; gate → check on true; gate → tell on false.
    doc["edges"] = json!([
        { "from": "backup", "to": "deploy", "when": "success" },
        { "from": "deploy", "to": "gate", "when": "success" },
        { "from": "gate", "to": "check", "when": "true" },
        { "from": "gate", "to": "undo", "when": "false" },
        { "from": "check", "to": "hook", "when": "success" },
        { "from": "undo", "to": "tell", "when": "always" }
    ]);
    let found = problems(&doc);
    assert!(found.is_empty(), "{found:#?}");
    // A branching step continues on true or false, never on success.
    doc["edges"][2]["when"] = json!("success");
    assert!(
        problems(&doc)
            .iter()
            .any(|p| p.code == "edge.when" && p.path == "/edges/2/when")
    );
}

#[tokio::test]
async fn a_kinds_own_check_refuses_a_verb_the_target_cannot_do() {
    let kinds = kinds();
    let refusing = Arc::new(ScriptedStep::new().with_problems(vec![Problem::new(
        "verb.unsupported",
        "/on",
        "this service cannot reload",
    )]));
    assert!(
        kinds
            .steps
            .register(
                StepKindSpec {
                    on: OnRule::Resource(&[]),
                    ..StepKindSpec::new("reload", "discovery", "Reload")
                },
                Runner::Code(refusing),
            )
            .taken()
    );
    assert!(
        kinds
            .steps
            .register(
                StepKindSpec {
                    on: OnRule::Resource(&[]),
                    ..StepKindSpec::new("restart", "discovery", "Restart")
                },
                Runner::Code(Arc::new(ScriptedStep::new())),
            )
            .taken()
    );
    let env = TestEnv::new();
    let cx = SaveContext {
        workspace: WorkspaceId::new(),
        may: &everyone,
        env: Some(&env),
    };
    let mut doc = base();
    doc["steps"]["again"] = json!({ "kind": "reload", "on": { "resource": "{{inputs.app}}" } });
    edges(&mut doc).push(json!({ "from": "tell", "to": "again", "when": "success" }));
    let found = validate(&from_value(&doc).unwrap(), &kinds, &cx).await;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].code, "verb.unsupported");
    assert_eq!(found[0].path, "/steps/again/on");
    assert_eq!(found[0].step.as_deref(), Some("again"));
    // Control: a verb the target can do saves.
    doc["steps"]["again"]["kind"] = json!("restart");
    assert_eq!(
        validate(&from_value(&doc).unwrap(), &kinds, &cx).await,
        [] as [crate::validate::Problem; 0]
    );
}

/// The read (`from_value`, which walks every part) and the validator together, timed.
#[test]
fn a_256_kib_document_validates_quickly() {
    let mut doc = base();
    // Long texts with a placeholder every few words, up to just under the size limit.
    let unit = "deployed {{steps.deploy.release}} of {{inputs.app}} at {{workspace.id}} ";
    let text = unit.repeat(240 * 1024 / unit.len() / 4);
    for i in 0..4 {
        doc["steps"][format!("note_{i}")] = json!({ "kind": "notify", "with": { "title": text } });
        edges(&mut doc)
            .push(json!({ "from": "hook", "to": format!("note_{i}"), "when": "success" }));
    }
    // Chain the notes so the document keeps one entry and every note follows `hook`.
    let kinds = kinds();
    // The best of three runs, as placeholder.rs's 256 KiB test takes the best of five: `cargo test`
    // runs this beside the crate's other tests on every core, and one run that gets half a core
    // takes twice as long.
    let (elapsed, parsed, found) = (0..3)
        .map(|_| {
            let started = std::time::Instant::now();
            let parsed = from_value(&doc).unwrap();
            let found = structure(&parsed, &kinds, &everyone);
            (started.elapsed(), parsed, found)
        })
        .min_by_key(|(elapsed, ..)| *elapsed)
        .unwrap();
    assert!(parsed.canonical().len() > 200 * 1024);
    assert!(found.is_empty(), "{found:#?}");
    // placeholder.rs's bounds: an unoptimised test build (229 to 314 ms measured idle) gets 2 s.
    let budget = if cfg!(debug_assertions) { 2_000 } else { 250 };
    assert!(
        elapsed.as_millis() < budget,
        "read and validated in {elapsed:?}"
    );
}

/// A step that lasts a while gets a default timeout that covers it (and a minute more), never past
/// its kind's longest; a timeout it names is kept (control: a step that names no duration keeps the
/// kind's default).
#[test]
fn a_steps_default_timeout_covers_what_it_lasts() {
    use std::time::Duration;
    let spec = StepKindSpec {
        lasts: &["/for"],
        max_timeout: Duration::from_hours(24 * 7),
        ..StepKindSpec::new("wait", "flow-steps-core", "Wait")
    };
    assert_eq!(
        spec.timeout_for(None, &json!({ "for": "1h" })),
        Duration::from_mins(61)
    );
    assert_eq!(
        spec.timeout_for(None, &json!({ "for": "30d" })),
        Duration::from_hours(24 * 7)
    );
    assert_eq!(
        spec.timeout_for(Some(Duration::from_hours(2)), &json!({ "for": "1h" })),
        Duration::from_hours(2)
    );
    assert_eq!(spec.timeout_for(None, &json!({})), Duration::from_mins(10));
    assert_eq!(
        spec.timeout_for(None, &json!({ "for": "{{inputs.x}}" })),
        Duration::from_mins(10)
    );
}

/// A declared `host:port` allows that port, and the scheme's own port needs no port declared
/// (the twins of the `host.undeclared` port case).
#[test]
fn a_declared_port_is_the_port_a_step_may_call() {
    let mut doc = base();
    doc["settings"]["hosts"] = json!(["hooks.example.org", "hooks.example.org:8443"]);
    doc["steps"]["hook"]["with"]["url"] = json!("https://hooks.example.org:8443/x");
    let found = problems(&doc);
    assert!(found.is_empty(), "{found:#?}");
    doc["steps"]["hook"]["with"]["url"] = json!("https://hooks.example.org:443/x");
    let found = problems(&doc);
    assert!(found.is_empty(), "{found:#?}");
    doc["steps"]["hook"]["with"]["url"] = json!("https://hooks.example.org:9443/x");
    assert!(problems(&doc).iter().any(|p| p.code == "host.undeclared"));
}

/// A step acts with the saver's rights, so its target never comes from a webhook trigger's fields,
/// which whoever calls the hook writes (control: the same workflow acting on an input saves, and an
/// event trigger's field, which names what the event is about, may be one).
#[test]
fn a_target_never_comes_from_a_webhook_caller() {
    let mut doc = base();
    doc["triggers"] = json!([{ "kind": "hook" }]);
    doc["steps"]["deploy"]["with"]["commit"] = json!("abc1234");
    doc["steps"]["tell"]["with"]["title"] = json!("Rolled back");
    let found = problems(&doc);
    assert!(found.is_empty(), "control: {found:#?}");
    doc["steps"]["deploy"]["on"]["resource"] = json!("{{trigger.delivery}}");
    let found = problems(&doc);
    assert!(
        found
            .iter()
            .any(|p| p.code == "on.untrusted" && p.path == "/steps/deploy/on"),
        "{found:#?}"
    );
    let mut doc = base();
    doc["steps"]["deploy"]["on"]["resource"] = json!("{{trigger.branch}}");
    let found = problems(&doc);
    assert!(found.iter().all(|p| p.code != "on.untrusted"), "{found:#?}");
}

/// A webhook's field passed on through an output that gives back what its step was given
/// (`StepKindSpec::carries`) is still the caller's: a target filled from it is `on.untrusted`
/// (control: an output the same kind computes may fill it).
#[test]
fn a_webhook_field_a_step_gives_back_is_still_the_callers() {
    let kinds = kinds();
    let relay = StepKindSpec {
        outputs: &[
            Output {
                name: "echo",
                kind: ValueKind::String,
                description: "",
            },
            Output {
                name: "made",
                kind: ValueKind::String,
                description: "",
            },
        ],
        carries: &["echo"],
        ..StepKindSpec::new("relay", "test", "Relay")
    };
    let code = Runner::Code(Arc::new(ScriptedStep::new()));
    assert!(kinds.steps.register(relay, code).taken());
    let mut doc = base();
    doc["triggers"] = json!([{ "kind": "hook" }]);
    doc["steps"]["deploy"]["with"]["commit"] = json!("abc1234");
    doc["steps"]["tell"]["with"]["title"] = json!("Rolled back");
    doc["steps"]["relay"] = json!({ "kind": "relay", "with": { "text": "{{trigger.delivery}}" } });
    edges(&mut doc).push(json!({ "from": "relay", "to": "backup", "when": "success" }));
    let found = |doc: &Value| structure(&from_value(doc).unwrap(), &kinds, &everyone);
    doc["steps"]["deploy"]["on"]["resource"] = json!("{{steps.relay.made}}");
    assert!(found(&doc).is_empty(), "control: {:#?}", found(&doc));
    doc["steps"]["deploy"]["on"]["resource"] = json!("{{steps.relay.echo}}");
    assert!(
        found(&doc)
            .iter()
            .any(|p| p.code == "on.untrusted" && p.path == "/steps/deploy/on"),
        "{:#?}",
        found(&doc)
    );
    // A kind may not say an output it does not declare carries anything.
    let liar = StepKindSpec {
        carries: &["nothing"],
        ..StepKindSpec::new("liar", "test", "Liar")
    };
    let code = Runner::Code(Arc::new(ScriptedStep::new()));
    assert!(!kinds.steps.register(liar, code).taken());
}

/// The documents of the placeholder menu fixture: the base, with triggers that give no field in
/// common, with those two and a trigger kind nobody registered (any field passes, so the menu
/// offers the fields of both, not only the common ones), with none, and one that branches
/// through a step of an unregistered kind.
fn menu_documents() -> Vec<(&'static str, Value)> {
    let mut two = base();
    two["triggers"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "kind": "hook" }));
    let mut unknown = two.clone();
    unknown["triggers"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "kind": "teleport" }));
    let mut none = base();
    none["triggers"] = json!([]);
    let target = json!({ "resource": "res_01J9ZQ8XW3V5T7Y2K4M6N8P0RS" });
    let branches = json!({
        "schema": "ever-flow/v1",
        "name": "Deploy, then back up or undo",
        "inputs": { "tries": { "type": "number", "default": 3 } },
        "triggers": [ { "kind": "manual" } ],
        "steps": {
            "deploy": { "kind": "deploy", "on": target },
            "probe": { "kind": "check", "with": { "url": "https://app.example.com/health" } },
            "ok": { "kind": "if", "with": { "condition": { "left": "{{steps.probe.status}}", "op": "eq", "right": 200 } } },
            "backup": { "kind": "backup", "on": target },
            "undo": { "kind": "rollback", "on": target },
            "mystery": { "kind": "teleport_step" },
            "tell": { "kind": "notify", "with": { "to": "saver", "title": "Done" } }
        },
        "edges": [
            { "from": "deploy", "to": "probe", "when": "success" },
            { "from": "probe", "to": "ok", "when": "always" },
            { "from": "ok", "to": "backup", "when": "true" },
            { "from": "ok", "to": "undo", "when": "false" },
            { "from": "backup", "to": "mystery", "when": "success" },
            { "from": "mystery", "to": "tell", "when": "success" },
            { "from": "undo", "to": "tell", "when": "success" }
        ]
    });
    vec![
        ("base", base()),
        ("fields-in-common", two),
        ("unregistered-trigger", unknown),
        ("no-trigger", none),
        ("branches", branches),
    ]
}

/// spec 082: `fixtures/placeholders.json`, the placeholders the validator accepts in each step,
/// trigger filter and input default of the menu documents, out of every one a menu could offer
/// (each input, the workspace's id and name, the fields of the document's registered trigger kinds,
/// the declared outputs of every step). The console's placeholder menu (`packages/plugins/flows`)
/// is checked against it, so it offers exactly what saves. `EVER_FLOW_BLESS=1` rewrites it; a stale
/// file fails.
#[test]
fn the_placeholder_menu_fixture_is_what_the_validator_accepts() {
    use std::collections::{BTreeMap, BTreeSet};

    let kinds = kinds();
    let mut documents = Vec::new();
    let (mut offered, mut refused) = (0, 0);
    for (name, value) in menu_documents() {
        let doc = from_value(&value).unwrap();
        let mut candidates: BTreeSet<String> = doc
            .inputs
            .keys()
            .map(|n| format!("{{{{inputs.{n}}}}}"))
            .collect();
        candidates.extend([
            "{{workspace.id}}".to_owned(),
            "{{workspace.name}}".to_owned(),
        ]);
        for trigger in &doc.triggers {
            for field in kinds
                .triggers
                .get(&trigger.kind)
                .iter()
                .flat_map(|k| k.spec.fields)
            {
                candidates.insert(format!("{{{{trigger.{}}}}}", field.name));
            }
        }
        for (id, step) in &doc.steps {
            for output in kinds
                .steps
                .get(&step.kind)
                .iter()
                .flat_map(|k| k.spec.outputs)
            {
                candidates.insert(format!("{{{{steps.{id}.{}}}}}", output.name));
            }
        }
        // Writes each candidate as `key` of the object at `at` (made when absent) and keeps those
        // the validator accepts there.
        let mut accepted = |at: String, key: &str| {
            let path = format!("{at}/{key}");
            let kept: Vec<String> = candidates
                .iter()
                .filter(|candidate| {
                    let mut probe = value.clone();
                    let slot = at.split('/').skip(1).fold(&mut probe, |here, token| {
                        match token.parse::<usize>() {
                            Ok(index) if here.is_array() => &mut here[index],
                            _ => &mut here[token],
                        }
                    });
                    slot[key] = json!(candidate);
                    let doc = from_value(&probe).unwrap();
                    !structure(&doc, &kinds, &everyone)
                        .iter()
                        .any(|p| p.code == "placeholder.unresolved" && p.path == path)
                })
                .cloned()
                .collect();
            offered += kept.len();
            refused += candidates.len() - kept.len();
            kept
        };
        let steps: BTreeMap<&String, Vec<String>> = doc
            .steps
            .keys()
            .map(|id| (id, accepted(format!("/steps/{id}/with"), "__menu")))
            .collect();
        let filters: Vec<Vec<String>> = (0..doc.triggers.len())
            .map(|i| accepted(format!("/triggers/{i}/filter"), "__menu"))
            .collect();
        // A default is a plain value: each candidate written as the whole default.
        let defaults: BTreeMap<&String, Vec<String>> = doc
            .inputs
            .keys()
            .map(|input| (input, accepted(format!("/inputs/{input}"), "default")))
            .collect();
        documents.push(json!({
            "name": name,
            "document": doc.to_value(),
            "steps": steps,
            "filters": filters,
            "defaults": defaults,
        }));
    }
    // Controls: the fixture holds both what a menu offers and what it must leave out.
    assert!(
        offered > 20 && refused > 20,
        "offered {offered}, refused {refused}"
    );
    let describe = |mut all: Vec<Value>| {
        all.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        all
    };
    let fixture = json!({
        "about": "Written by the_placeholder_menu_fixture_is_what_the_validator_accepts (crates/contracts/flow/src/validate/tests.rs): for each document, the placeholders the validator accepts in each step's `with`, each trigger's `filter` and each input's `default`. EVER_FLOW_BLESS=1 rewrites it.",
        "kinds": {
            "steps": describe(kinds.steps.all().iter().map(|k| k.spec.describe()).collect()),
            "triggers": describe(kinds.triggers.all().iter().map(|k| k.spec.describe()).collect()),
        },
        "documents": documents,
    });
    let generated = format!("{}\n", serde_json::to_string_pretty(&fixture).unwrap());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/placeholders.json");
    if std::env::var_os("EVER_FLOW_BLESS").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    assert!(
        committed == generated,
        "fixtures/placeholders.json is stale: run the test with EVER_FLOW_BLESS=1"
    );
}

/// spec 082: `fixtures/list-writes.json`, the validator's answer to documents as the console's list
/// writes them back: a step line holding a kind that answers yes or no, an `if` line holding one
/// that does not, and a step whose kind the list changed, with its `on` and `with` kept or dropped
/// (control: its kind kept). The sample's `deploy` (`timeout: "20m"`) changed to `http_request` (at
/// most 10 minutes), its timeout kept or dropped, and a timeout that fits kept. The console's list
/// is checked against it, so it refuses or drops what the server refuses. `EVER_FLOW_BLESS=1`
/// rewrites it; a stale file fails.
#[test]
fn the_list_writes_fixture_is_what_the_validator_answers() {
    let document = |steps: Value, edges: Value| {
        json!({
            "schema": "ever-flow/v1", "name": "Written by the list",
            "inputs": { "app": { "type": "resource", "required": true } },
            "steps": steps, "edges": edges,
        })
    };
    let backup = json!({ "kind": "backup", "on": { "resource": "{{inputs.app}}" },
                         "with": { "scope": "databases" } });
    let cases = [
        (
            "a_step_line_holding_an_if",
            document(
                json!({ "ask": { "kind": "if" }, "tell": { "kind": "notify" } }),
                json!([{ "from": "ask", "to": "tell", "when": "success" }]),
            ),
        ),
        (
            "an_if_line_holding_a_plain_kind",
            document(
                json!({ "ask": { "kind": "check", "with": { "url": "https://example.com/health" } },
                        "yes": { "kind": "notify" } }),
                json!([{ "from": "ask", "to": "yes", "when": "true" }]),
            ),
        ),
        (
            "a_kind_changed_keeping_on_and_with",
            document(
                json!({ "save": { "kind": "notify", "on": backup["on"], "with": backup["with"] } }),
                json!([]),
            ),
        ),
        // Saves against this registry, whose `notify` takes no title and needs no permission
        // (production's needs `with.title` and `teams:read`): what it shows is that the old `on`
        // and `with` no longer cause `on.kind` and `with.schema`.
        (
            "a_kind_changed",
            document(json!({ "save": { "kind": "notify" } }), json!([])),
        ),
        (
            "a_kind_kept",
            document(json!({ "save": backup }), json!([])),
        ),
        (
            "a_kind_changed_keeping_its_timeout",
            document(
                json!({ "deploy": { "kind": "http_request", "timeout": "20m" } }),
                json!([]),
            ),
        ),
        (
            "a_kind_changed_dropping_its_timeout",
            document(json!({ "deploy": { "kind": "http_request" } }), json!([])),
        ),
        (
            "a_kind_changed_keeping_a_timeout_that_fits",
            document(
                json!({ "deploy": { "kind": "http_request", "timeout": "10m" } }),
                json!([]),
            ),
        ),
    ];
    let kinds = kinds();
    let written: Vec<Value> = cases
        .into_iter()
        .map(|(name, value)| {
            let doc = from_value(&value).unwrap();
            let problems: Vec<Value> = structure(&doc, &kinds, &everyone)
                .iter()
                .map(|p| json!({ "code": p.code, "path": p.path }))
                .collect();
            json!({ "name": name, "document": doc.to_value(), "problems": problems })
        })
        .collect();
    // Controls: the server refuses the first three, saves the next two, refuses the timeout the
    // new kind does not take and saves the last two.
    let refused: Vec<bool> = written
        .iter()
        .map(|case| !case["problems"].as_array().unwrap().is_empty())
        .collect();
    assert_eq!(
        refused,
        [true, true, true, false, false, true, false, false],
        "{written:#?}"
    );
    let fixture = json!({
        "about": "Written by the_list_writes_fixture_is_what_the_validator_answers (crates/contracts/flow/src/validate/tests.rs): documents as the console's list writes them back, each with the validator's problems (code and path). EVER_FLOW_BLESS=1 rewrites it.",
        "cases": written,
    });
    let generated = format!("{}\n", serde_json::to_string_pretty(&fixture).unwrap());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/list-writes.json");
    if std::env::var_os("EVER_FLOW_BLESS").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    assert!(
        committed == generated,
        "fixtures/list-writes.json is stale: run the test with EVER_FLOW_BLESS=1"
    );
}
