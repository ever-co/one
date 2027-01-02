use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Condition, MountKind, Restart, read, read_yaml};
use crate::FindingKind;

fn fixtures() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/compose");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "yml"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&p).unwrap(),
            )
        })
        .collect()
}

/// The file as JSON, merge keys applied: what the reader reads.
fn raw(text: &str) -> Value {
    let mut yaml = super::values::compose(text).unwrap();
    yaml.apply_merge().unwrap();
    serde_json::to_value(&yaml).unwrap()
}

/// Every key path at the levels the reader reads key by key.
fn key_paths(doc: &Value) -> BTreeSet<String> {
    fn keys(out: &mut BTreeSet<String>, map: &Value, path: &str) {
        if let Some(map) = map.as_object() {
            for key in map.keys() {
                out.insert(format!("{path}.{key}"));
            }
        }
    }
    let mut out = BTreeSet::new();
    let top = doc.as_object().unwrap();
    for (key, value) in top {
        out.insert(key.clone());
        if key == "volumes" {
            keys(&mut out, value, "volumes");
        }
    }
    for (name, service) in top["services"].as_object().unwrap() {
        let at = format!("services.{name}");
        keys(&mut out, service, &at);
        keys(
            &mut out,
            &service["healthcheck"],
            &format!("{at}.healthcheck"),
        );
        if service["build"].is_object() {
            keys(&mut out, &service["build"], &format!("{at}.build"));
        }
        let deploy = &service["deploy"];
        keys(&mut out, deploy, &format!("{at}.deploy"));
        keys(
            &mut out,
            &deploy["resources"],
            &format!("{at}.deploy.resources"),
        );
        keys(
            &mut out,
            &deploy["resources"]["limits"],
            &format!("{at}.deploy.resources.limits"),
        );
        keys(
            &mut out,
            &deploy["restart_policy"],
            &format!("{at}.deploy.restart_policy"),
        );
    }
    out
}

/// The key paths of `text` a reading left unaccounted for.
fn unaccounted(text: &str, accounted: &BTreeSet<String>) -> Vec<String> {
    key_paths(&raw(text))
        .into_iter()
        .filter(|k| !accounted.contains(k))
        .collect()
}

/// A-H05-8: thirty real-world files read, every service read, every key accounted for (mapped,
/// or in the report).
#[test]
fn every_key_of_thirty_real_files_is_accounted_for() {
    let files = fixtures();
    assert_eq!(files.len(), 30);
    for (name, text) in &files {
        let compose = read_yaml(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let services = raw(text)["services"].as_object().unwrap().len();
        assert_eq!(compose.services.len(), services, "{name}");
        let missing = unaccounted(text, &compose.accounted());
        assert!(missing.is_empty(), "{name}: unaccounted {missing:?}");
    }
}

/// Known-bad control for the property above: a planted key nobody reads is reported, never
/// dropped; and a reading that loses a finding fails the check.
#[test]
fn a_planted_key_is_reported_and_a_lost_one_fails_the_check() {
    let text = "services:\n  web:\n    image: a/b:1\n    frobnicate: 3\n    deploy:\n      placement:\n        constraints: [x]\n";
    let compose = read_yaml(text).unwrap();
    let reported: Vec<&str> = compose
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::Unsupported)
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(
        reported,
        ["services.web.deploy.placement", "services.web.frobnicate"]
    );
    let mut lossy = compose.accounted();
    lossy.remove("services.web.frobnicate");
    assert_eq!(unaccounted(text, &lossy), ["services.web.frobnicate"]);
}

#[test]
fn a_service_maps_its_keys() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/compose/27-long-forms.yml"),
    )
    .unwrap();
    let compose = read_yaml(&text).unwrap();
    assert_eq!(compose.name.as_deref(), Some("shop"));
    let web = &compose.services[0];
    assert_eq!(web.name, "web");
    // Ports: the long form, a bare UDP port, a range (its first port).
    assert_eq!(
        web.ports
            .iter()
            .map(|p| (p.target, p.published, p.protocol.as_str()))
            .collect::<Vec<_>>(),
        [
            (8080, Some(80), "tcp"),
            (9090, None, "udp"),
            (8000, Some(8000), "tcp")
        ]
    );
    // Volumes: a read-only bind, an anonymous volume.
    assert_eq!(web.volumes[0].kind, MountKind::Bind);
    assert!(web.volumes[0].read_only);
    assert_eq!(web.volumes[1].kind, MountKind::Anonymous);
    // Healthcheck: CMD argv, durations in seconds (1500ms rounds up); `start_interval` reported.
    let check = web.healthcheck.as_ref().unwrap();
    assert_eq!(check.test[0], "wget");
    assert_eq!(
        (check.interval_s, check.timeout_s, check.start_period_s),
        (Some(60), Some(2), Some(40))
    );
    assert!(
        compose
            .findings
            .iter()
            .any(|f| f.path == "services.web.healthcheck.start_interval")
    );
    // depends_on with conditions.
    assert_eq!(
        web.depends_on
            .iter()
            .map(|d| (d.service.as_str(), d.condition))
            .collect::<Vec<_>>(),
        // (by service, in either form: start order does not depend on it)
        [
            ("cache", Condition::Started),
            ("jobs", Condition::Completed)
        ]
    );
    let jobs = &compose.services[1];
    assert_eq!(jobs.command.as_deref().unwrap(), ["./migrate", "--yes"]);
    assert_eq!(jobs.restart, Some(Restart::No));
    assert!(jobs.healthcheck.as_ref().unwrap().disabled);
    assert!(
        compose.services[2].healthcheck.as_ref().unwrap().disabled,
        "NONE"
    );
}

#[test]
fn deploy_limits_legacy_keys_and_merge_keys_map() {
    let api = read_yaml(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/compose/21-node-mongo.yml"),
        )
        .unwrap(),
    )
    .unwrap();
    let a = &api.services[0];
    assert_eq!(
        (a.replicas, a.cpus, a.memory_bytes, a.restart),
        (
            Some(2),
            Some(0.5),
            Some(512 * 1024 * 1024),
            Some(Restart::OnFailure)
        )
    );
    assert!(
        api.findings
            .iter()
            .any(|f| f.path == "services.api.deploy.resources.reservations")
    );
    assert_eq!(api.services[1].volumes[1].kind, MountKind::Tmpfs);

    let legacy = read_yaml(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/compose/28-legacy-v2.yml"),
        )
        .unwrap(),
    )
    .unwrap();
    let app = &legacy.services[0];
    assert_eq!(
        (app.replicas, app.cpus, app.memory_bytes),
        (Some(2), Some(1.5), Some(1024 * 1024 * 1024))
    );
    assert!(
        legacy
            .findings
            .iter()
            .any(|f| f.path == "version" && f.kind == FindingKind::Ignored)
    );
    assert!(
        legacy
            .findings
            .iter()
            .any(|f| f.path == "services.app.links")
    );

    // `<<: *shared` gives the n8n services their environment and dependencies.
    let n8n = read_yaml(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/compose/09-n8n-postgres.yml"),
        )
        .unwrap(),
    )
    .unwrap();
    let worker = n8n
        .services
        .iter()
        .find(|s| s.name == "n8n-worker")
        .unwrap();
    assert_eq!(worker.environment["DB_TYPE"].as_deref(), Some("postgresdb"));
    assert_eq!(worker.depends_on[0].condition, Condition::Healthy);
    assert_eq!(worker.command.as_deref().unwrap(), ["worker"]);
    assert!(
        n8n.findings
            .iter()
            .any(|f| f.path == "x-shared" && f.kind == FindingKind::Ignored)
    );
}

#[test]
fn strings_split_sizes_and_durations_read_as_compose_reads_them() {
    assert_eq!(
        super::split_words(r#"sh -c "sleep 10 && run" 'a b'"#),
        ["sh", "-c", "sleep 10 && run", "a b"]
    );
    assert_eq!(super::bytes("512m"), Some(512 * 1024 * 1024));
    assert_eq!(super::bytes("1.5GB"), Some(1_610_612_736));
    assert_eq!(super::bytes("128mb"), Some(128 * 1024 * 1024));
    assert_eq!(super::bytes("lots"), None);
    assert_eq!(super::seconds("1m30s"), Some(90));
    assert_eq!(super::seconds("1500ms"), Some(2));
    assert_eq!(super::seconds("2h"), Some(7200));
    assert_eq!(super::seconds("soon"), None);
    // A duration too long to hold is refused, never wrapped.
    assert_eq!(
        super::seconds("99999999999999999999h99999999999999999999h"),
        None
    );
}

#[test]
fn what_is_not_a_compose_file_is_refused() {
    assert!(read_yaml("services: [").is_err());
    assert!(read(&serde_json::json!({ "version": "3" })).is_err());
    assert!(read(&serde_json::json!({ "services": { "web": 3 } })).is_err());
}

/// Spec 026 / A-H05-17: a stack written as a Compose file reads back to the same services (every
/// fixture: read, written, read again).
#[test]
fn a_written_file_reads_back_to_the_same_services() {
    for (name, text) in fixtures() {
        let first = read_yaml(&text).unwrap();
        let written = super::write(first.name.as_deref(), &first.services)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let again = read_yaml(&written).unwrap_or_else(|e| {
            panic!(
                "{name}: {e}
{written}"
            )
        });
        assert_eq!(again.name, first.name, "{name}");
        let mut before = first.services.clone();
        // What the reader notes and does not apply (`secrets`, `profiles`, ...) is not written: the
        // file written declares none of it.
        for service in &mut before {
            service.unapplied.clear();
        }
        let mut after = again.services.clone();
        before.sort_by(|a, b| a.name.cmp(&b.name));
        after.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            after, before,
            "{name}
{written}"
        );
        assert!(
            again
                .findings
                .iter()
                .all(|f| f.kind != FindingKind::Unsupported),
            "{name}: the writer writes only what the reader reads: {:?}",
            again.findings
        );
    }
}

/// A `volumes` entry the reader cannot read as a mount (a long form with no `target`, a list) is
/// said at its path, and `volumes` that is not a list at `volumes`, never left out unsaid; the
/// mounts it reads are kept.
#[test]
fn a_mount_the_reader_cannot_read_is_said() {
    let compose = read_yaml(
        "services:\n  web:\n    image: example.com/web:1\n    volumes:\n      - ./data:/data\n      - type: bind\n        source: ./up\n      - [a, b]\n  db:\n    image: example.com/db:1\n    volumes: ./db:/db\n",
    )
    .unwrap();
    let targets: Vec<&str> = compose.services[0]
        .volumes
        .iter()
        .map(|m| m.target.as_str())
        .collect();
    assert_eq!(targets, ["/data"]);
    assert_eq!(
        compose.services[1].volumes,
        [] as [crate::compose::VolumeMount; 0]
    );
    let said: Vec<(&str, FindingKind)> = compose
        .findings
        .iter()
        .filter(|f| f.path.contains("volumes"))
        .map(|f| (f.path.as_str(), f.kind))
        .collect();
    assert_eq!(
        said,
        [
            ("services.web.volumes.1", FindingKind::Unsupported),
            ("services.web.volumes.2", FindingKind::Unsupported),
            ("services.db.volumes", FindingKind::Unsupported),
        ]
    );
}

/// Compose's `$$` escape is read in a value with no interpolation; a value with interpolation is
/// kept as written and reported (H37 resolves it); the writer escapes every `$`, so a value with a
/// `$` exports to a file plain tools read as written, and it reads back the same.
#[test]
fn dollars_are_escaped_and_interpolation_is_reported() {
    let text = "services:\n  web:\n    image: a/b:1\n    command: sh -c \"echo $$HOME\"\n    environment:\n      LITERAL: \"$${X}\"\n      FROM_HOST: ${Y}\n";
    let read = read_yaml(text).unwrap();
    let web = &read.services[0];
    assert_eq!(web.command.as_deref().unwrap(), ["sh", "-c", "echo $HOME"]);
    assert_eq!(web.environment["LITERAL"].as_deref(), Some("${X}"));
    assert_eq!(web.environment["FROM_HOST"].as_deref(), Some("${Y}"));
    let reported: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.kind == FindingKind::Unsupported)
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(reported, ["services.web.environment.FROM_HOST"]);

    let written = super::write(None, &read.services).unwrap();
    assert!(
        written.contains("$$HOME") && written.contains("$${Y}"),
        "{written}"
    );
    let again = read_yaml(&written).unwrap();
    assert_eq!(again.services, read.services, "{written}");
    assert!(again.findings.is_empty(), "{:?}", again.findings);
}

/// Compose's own tags read as Compose reads them in one file. `!override` is the value itself and
/// `!reset` is no value, so neither leaves a key of its own behind (read as a one-key mapping, the
/// service would have no build, and `!override` would come back as an unsupported key). Any other
/// local tag, and a merge (`<<`) of a tagged value, are refused.
#[test]
fn compose_tags_read_as_compose_reads_them_in_one_file() {
    let read = read_yaml(
        "services:\n  web: !override\n    build: !override {context: app}\n    image: !reset x\n    \
         ports: !override ['8080:80']\n",
    )
    .unwrap();
    let web = &read.services[0];
    assert_eq!(
        web.build.as_ref().map(|b| b.context.as_str()),
        Some("app"),
        "{web:?}"
    );
    assert_eq!(web.image, None);
    assert_eq!(web.ports.len(), 1, "{web:?}");
    assert!(read.findings.is_empty(), "{:?}", read.findings);
    for (text, why) in [
        (
            "services:\n  web:\n    image: !custom x\n",
            "the file uses the tag `!custom`, which Compose does not define",
        ),
        (
            "services:\n  web:\n    image: x\n    <<: !override {build: app}\n",
            "the file merges (`<<`) a value tagged `!override`",
        ),
    ] {
        let got = read_yaml(text).map(|c| c.services.len());
        assert!(
            matches!(&got, Err(e) if e.to_string().contains(why)),
            "{text}: {got:?}"
        );
    }
}

/// A file whose tags spell out past 4 MiB is refused before anything is built, through both entry
/// points: `read_yaml` and `read_yaml_with` (the apps import and the deploy flow). A `%TAG` prefix
/// of 64 KiB on 100 nodes is 6.5 MB of tags; a build that keeps them whole would hold about 2 GB
/// for a 256 KiB file.
#[test]
fn a_file_whose_tags_spell_out_past_the_text_limit_is_refused() {
    let text = format!(
        "%TAG !e! tag:{}:\n---\nx-tags: [{}]\nservices:\n  web:\n    image: x\n",
        "a".repeat(64 << 10),
        vec!["!e!a x"; 100].join(", ")
    );
    let words = "more than 4 MiB of text once its tags are spelled out";
    let got = read_yaml(&text).map(|c| c.services.len());
    assert!(
        matches!(&got, Err(e) if e.to_string().contains(words)),
        "{got:?}"
    );
    let got = super::read_yaml_with(&text, &super::Variables::default()).map(|c| c.services.len());
    assert!(
        matches!(&got, Err(e) if e.to_string().contains(words)),
        "{got:?}"
    );
}

/// The two errors the Compose reader meets after the pass name the rule and say what to do, as the
/// crate's refusals do: a key that is not text (`serde_json` alone says "key must be a string") and
/// a merge (`<<`) of something that is not a mapping (`serde_norway` alone says "expected a mapping
/// or list of mappings for merging, but found scalar"). The inline check shows them at create.
#[test]
fn the_readers_own_errors_name_the_rule() {
    for (text, words) in [
        (
            "services:\n  web:\n    image: x\n    labels: {~: a}\n",
            "not readable: the file has a key that is not text (null, a list or a mapping): \
             write each key as text",
        ),
        (
            "services:\n  web:\n    <<: 1\n    image: x\n",
            "not readable: the file merges (`<<`) something that is not a mapping: merge a \
             mapping, or a list of mappings",
        ),
    ] {
        let got = read_yaml(text).map(|c| c.services.len());
        assert_eq!(
            got.map_err(|e| e.to_string()),
            Err(words.to_owned()),
            "{text}"
        );
    }
}

/// A stack's service carries what it runs with, as a deploy reads it and never as the file's text:
/// each dependency with when it counts as up, its `expose` ports, a healthcheck that is a bare
/// fetch of the service as its probe (port and path), its replicas, its CPU and memory limits (in
/// millicores and MiB) and its restart policy. The keys it declares that the stack does not carry
/// are listed by name (`not_carried`): a command, an entrypoint, a healthcheck that is not a bare
/// fetch of the service, `user`, `read_only: true`, the keys the reader notes and does not apply
/// (`network_mode`, `profiles`, `secrets`, `configs`), and the mounts of a named volume the file
/// configures at its top level (`external: true`; `external: false` configures nothing). A key that
/// sets its default (`privileged: false`) or a disabled healthcheck is not listed. No value of the
/// file is carried.
#[test]
fn what_a_stack_service_runs_with_is_carried() {
    let file = "\
services:
  web:
    image: example.com/web:1
    command: [serve, command-literal-0x91]
    expose: [9000, \"9001\"]
    healthcheck:
      test: [CMD, curl, -f, \"http://localhost:8081/health\"]
    deploy:
      replicas: 3
      resources: {limits: {cpus: \"0.5\", memory: 256M}}
    restart: on-failure
    depends_on:
      db: {condition: service_healthy}
      migrate: {condition: service_completed_successfully}
      cache: {condition: service_started}
  db:
    image: example.com/db:1
    healthcheck: {test: [CMD-SHELL, pg_isready -U literal-0x93]}
    volumes: [\"data:/var/lib/data\", \"plain:/srv\"]
    secrets: [db_password]
    profiles: [debug]
    user: \"999\"
    privileged: false
  cache:
    image: example.com/cache:1
    healthcheck: {disable: true}
    network_mode: host
    configs: [conf]
    read_only: true
    volumes: [\"plain:/srv\"]
  migrate:
    image: example.com/m:1
    entrypoint: /bin/migrate literal-0x94
    restart: \"no\"
volumes:
  data: {external: true}
  plain: {external: false}
";
    let read = read_yaml(file).unwrap();
    let stack = serde_json::to_value(crate::compose::stack(&read)).unwrap();
    let services = &stack["services"];
    let web = &services[0];
    assert_eq!(web["expose"], serde_json::json!([9000, 9001]), "{web}");
    assert_eq!(
        web["probe"],
        serde_json::json!({ "port": 8081, "path": "/health" }),
        "{web}"
    );
    assert_eq!(
        (
            &web["replicas"],
            &web["cpu_millis"],
            &web["memory_mib"],
            &web["restart"]
        ),
        (
            &serde_json::json!(3),
            &serde_json::json!(500),
            &serde_json::json!(256),
            &serde_json::json!("on_failure")
        ),
        "{web}"
    );
    assert_eq!(
        web["depends_on"],
        serde_json::json!([
            { "service": "cache", "condition": "started" },
            { "service": "db", "condition": "healthy" },
            { "service": "migrate", "condition": "completed" }
        ]),
        "{web}"
    );
    let not_carried: Vec<&Value> = (0..4).map(|i| &services[i]["not_carried"]).collect();
    assert_eq!(
        not_carried,
        [
            &serde_json::json!(["command"]),
            &serde_json::json!(["healthcheck", "user", "profiles", "secrets", "volumes"]),
            &serde_json::json!(["read_only", "network_mode", "configs"]),
            &serde_json::json!(["entrypoint"]),
        ],
        "{services}"
    );
    assert!(services[1].get("probe").is_none(), "{}", services[1]);
    assert_eq!(services[3]["restart"], "no", "{}", services[3]);
    let wire = stack.to_string();
    for literal in [
        "command-literal-0x91",
        "literal-0x93",
        "literal-0x94",
        "pg_isready",
        "db_password",
    ] {
        assert!(!wire.contains(literal), "{literal}: {wire}");
    }
}

/// The stack of a file: its services as the detection's document writes them.
fn stack_services(file: &str) -> Value {
    let read = read_yaml(file).unwrap();
    serde_json::to_value(crate::compose::stack(&read)).unwrap()["services"].clone()
}

/// The service named `name` of `services`.
fn named<'a>(services: &'a Value, name: &str) -> &'a Value {
    services
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["name"] == name)
        .unwrap_or(&Value::Null)
}

/// Only a healthcheck that is a bare fetch of the service maps to its probe: one `curl -f` (`-s`,
/// `-S` besides, or a cluster, `-fsS`) or `wget` (`-q`, `--spider`) of `http://localhost` or
/// `127.0.0.1`, a numeric port (80 when none), a path in the probe's grammar of at most 64 bytes,
/// in the exec form or the shell form, optionally ending in `|| exit 1`. Every other check is never
/// rewritten into a probe: it is a key not carried (so the plan blocks at it), with no probe, and
/// none of its values reaches the document: a pipe, a header, a query, credentials, a second
/// command, a body check, another tool, curl without `-f`, another host, a long path, a second URL,
/// a POST.
#[test]
fn a_healthcheck_maps_only_as_a_bare_fetch() {
    let long = format!("/{}", "a".repeat(64));
    let file = format!(
        "\
services:
  exec: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"http://localhost:8081/health\"]}}}}
  shell: {{image: example.com/a:1, healthcheck: {{test: [CMD-SHELL, \"curl -fsS http://127.0.0.1:3000/ready || exit 1\"]}}}}
  wget: {{image: example.com/a:1, healthcheck: {{test: [CMD, wget, --spider, -q, \"http://localhost/healthz\"]}}}}
  text: {{image: example.com/a:1, healthcheck: {{test: \"curl --fail --silent 'http://localhost:9000/'\"}}}}
  pipe: {{image: example.com/a:1, healthcheck: {{test: [CMD-SHELL, \"curl -sf http://localhost:8080/actuator/health | grep -q UP\"]}}}}
  header: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, -H, \"Authorization: Bearer header-literal-0x95\", \"http://localhost:8080/health\"]}}}}
  query: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"http://localhost:8081/health?token=probe-literal-0x92\"]}}}}
  user: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, -u, \"admin:cred-literal-0x96\", \"http://localhost/health\"]}}}}
  userinfo: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"http://admin:cred-literal-0x97@localhost/health\"]}}}}
  second: {{image: example.com/a:1, healthcheck: {{test: [CMD-SHELL, \"curl -f http://localhost/health && pg_isready\"]}}}}
  body: {{image: example.com/a:1, healthcheck: {{test: [CMD-SHELL, \"curl -fs http://localhost/health | grep -q body-literal-0x98\"]}}}}
  tool: {{image: example.com/a:1, healthcheck: {{test: [CMD, nc, -z, localhost, \"5432\"]}}}}
  nofail: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -s, \"http://localhost/health\"]}}}}
  host: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"http://0.0.0.0:8080/health\"]}}}}
  long: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"http://localhost:8080{long}\"]}}}}
  twice: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"http://localhost/a\", \"http://localhost/b\"]}}}}
  post: {{image: example.com/a:1, healthcheck: {{test: [CMD, wget, -q, --post-data, x, \"http://localhost/\"]}}}}
  tls: {{image: example.com/a:1, healthcheck: {{test: [CMD, curl, -f, \"https://localhost/health\"]}}}}
"
    );
    let services = stack_services(&file);
    for (name, port, path) in [
        ("exec", 8081, "/health"),
        ("shell", 3000, "/ready"),
        ("wget", 80, "/healthz"),
        ("text", 9000, "/"),
    ] {
        let service = named(&services, name);
        assert_eq!(
            service["probe"],
            serde_json::json!({ "port": port, "path": path }),
            "{service}"
        );
        assert_eq!(service["not_carried"], serde_json::json!([]), "{service}");
    }
    for name in [
        "pipe", "header", "query", "user", "userinfo", "second", "body", "tool", "nofail", "host",
        "long", "twice", "post", "tls",
    ] {
        let service = named(&services, name);
        assert!(service.get("probe").is_none(), "{service}");
        assert_eq!(
            service["not_carried"],
            serde_json::json!(["healthcheck"]),
            "{service}"
        );
    }
    let wire = services.to_string();
    for literal in [
        "header-literal-0x95",
        "probe-literal-0x92",
        "cred-literal-0x96",
        "cred-literal-0x97",
        "body-literal-0x98",
        "actuator",
    ] {
        assert!(!wire.contains(literal), "{literal}: {wire}");
    }
}

/// A key whose value the reader takes and cannot read is a key not carried, so the plan blocks at
/// it, never dropped: `restart: on-failure:3` (a retry count, which would otherwise run as the
/// kind's `always`), an `expose` range, a limit or a count that is not one, a restart condition the
/// reader does not know. What it reads is carried.
#[test]
fn a_value_the_reader_cannot_read_is_not_carried() {
    let file = "\
services:
  retry: {image: example.com/a:1, restart: \"on-failure:3\"}
  range: {image: example.com/a:1, expose: [\"9000\", \"3000-3005\"]}
  limits: {image: example.com/a:1, cpus: many, mem_limit: lots, scale: two}
  deployed:
    image: example.com/a:1
    deploy:
      replicas: several
      resources: {limits: {cpus: \"half\", memory: plenty}}
      restart_policy: {condition: sometimes}
  read: {image: example.com/a:1, restart: on-failure, expose: [9000, \"9001/tcp\"], cpus: 0.5, mem_limit: 64m, scale: 2}
";
    let services = stack_services(file);
    let not_carried = |name: &str| named(&services, name)["not_carried"].clone();
    assert_eq!(not_carried("retry"), serde_json::json!(["restart"]));
    assert!(named(&services, "retry").get("restart").is_none());
    assert_eq!(not_carried("range"), serde_json::json!(["expose"]));
    assert_eq!(
        named(&services, "range")["expose"],
        serde_json::json!([9000])
    );
    assert_eq!(
        not_carried("limits"),
        serde_json::json!(["scale", "cpus", "mem_limit"])
    );
    assert_eq!(
        not_carried("deployed"),
        serde_json::json!([
            "deploy.replicas",
            "deploy.resources.limits.cpus",
            "deploy.resources.limits.memory",
            "deploy.restart_policy.condition"
        ])
    );
    let read = named(&services, "read");
    assert_eq!(read["not_carried"], serde_json::json!([]), "{read}");
    assert_eq!(
        (
            &read["restart"],
            &read["expose"],
            &read["cpu_millis"],
            &read["memory_mib"],
            &read["replicas"]
        ),
        (
            &serde_json::json!("on_failure"),
            &serde_json::json!([9000, 9001]),
            &serde_json::json!(500),
            &serde_json::json!(64),
            &serde_json::json!(2)
        ),
        "{read}"
    );
}

/// Only what makes a named volume other than a plain local one makes its mounts a key not carried:
/// `external: true`, a `driver` other than `local`, and `driver_opts` (which can mount a host
/// path). `driver: local`, a `name`, `labels` and `external: false` change nothing about the volume
/// a deploy makes.
#[test]
fn only_what_makes_a_volume_other_than_plain_is_not_carried() {
    let file = "\
services:
  local: {image: example.com/a:1, volumes: [\"local:/data\"]}
  named: {image: example.com/a:1, volumes: [\"named:/data\"]}
  labeled: {image: example.com/a:1, volumes: [\"labeled:/data\"]}
  kept: {image: example.com/a:1, volumes: [\"kept:/data\"]}
  outside: {image: example.com/a:1, volumes: [\"outside:/data\"]}
  remote: {image: example.com/a:1, volumes: [\"remote:/data\"]}
  bound: {image: example.com/a:1, volumes: [\"bound:/data\"]}
volumes:
  local: {driver: local}
  named: {name: example-data}
  labeled: {labels: {com.example.team: data}}
  kept: {external: false, driver: local}
  outside: {external: true}
  remote: {driver: nfs}
  bound: {driver_opts: {type: none, o: bind, device: /srv/data}}
";
    let services = stack_services(file);
    for (name, expected) in [
        ("local", serde_json::json!([])),
        ("named", serde_json::json!([])),
        ("labeled", serde_json::json!([])),
        ("kept", serde_json::json!([])),
        ("outside", serde_json::json!(["volumes"])),
        ("remote", serde_json::json!(["volumes"])),
        ("bound", serde_json::json!(["volumes"])),
    ] {
        let service = named(&services, name);
        assert_eq!(service["not_carried"], expected, "{service}");
    }
}

/// Another name or a fixed address on a network (`aliases`, `ipv4_address`, `ipv6_address`,
/// `link_local_ips`) and a link under another name (`db:database`) are keys not carried: a name the
/// stack's one network does not give, which an app may use to reach its database. Joining a
/// network, and a link by the service's own name, change no name.
#[test]
fn another_name_on_a_network_or_a_link_is_not_carried() {
    let file = "\
services:
  db: {image: example.com/db:1}
  aliased: {image: example.com/a:1, networks: {default: {aliases: [database]}}}
  fixed: {image: example.com/a:1, networks: {back: {ipv4_address: 172.16.238.10}}}
  fixed6: {image: example.com/a:1, networks: {back: {ipv6_address: \"2001:db8::10\"}}}
  joined: {image: example.com/a:1, networks: [default, back]}
  plain: {image: example.com/a:1, networks: {default: {}, back: null}}
  linked: {image: example.com/a:1, links: [\"db:database\"]}
  same: {image: example.com/a:1, links: [db, \"db:db\"]}
networks:
  back: {}
";
    let services = stack_services(file);
    for (name, expected) in [
        ("aliased", serde_json::json!(["networks"])),
        ("fixed", serde_json::json!(["networks"])),
        ("fixed6", serde_json::json!(["networks"])),
        ("joined", serde_json::json!([])),
        ("plain", serde_json::json!([])),
        ("linked", serde_json::json!(["links"])),
        ("same", serde_json::json!([])),
    ] {
        let service = named(&services, name);
        assert_eq!(service["not_carried"], expected, "{service}");
    }
}

/// Wget's usual quiet and retry flags (`--no-verbose`, `-nv`, `--tries=<n>`) still make a bare
/// fetch, in the exec form and the shell form. A path with a `.` or `..` segment, which curl
/// removes before sending, is not one, nor is `--tries=0`, which retries for ever.
#[test]
fn wgets_quiet_and_retry_flags_map_and_a_dot_segment_does_not() {
    let file = "\
services:
  verbose: {image: example.com/a:1, healthcheck: {test: [CMD, wget, --no-verbose, --tries=1, --spider, \"http://localhost:8080/health\"]}}
  shell: {image: example.com/a:1, healthcheck: {test: [CMD-SHELL, \"wget -nv --tries=3 --spider http://127.0.0.1:3000/ready || exit 1\"]}}
  up: {image: example.com/a:1, healthcheck: {test: [CMD, curl, -f, \"http://localhost:8080/a/../health\"]}}
  here: {image: example.com/a:1, healthcheck: {test: [CMD, curl, -f, \"http://localhost:8080/./health\"]}}
  last: {image: example.com/a:1, healthcheck: {test: [CMD, wget, -q, --spider, \"http://localhost:8080/health/..\"]}}
  forever: {image: example.com/a:1, healthcheck: {test: [CMD, wget, --tries=0, --spider, \"http://localhost:8080/health\"]}}
  words: {image: example.com/a:1, healthcheck: {test: [CMD, wget, --tries=many, --spider, \"http://localhost:8080/health\"]}}
  assigned: {image: example.com/a:1, healthcheck: {test: \"PROXY=x wget -q --spider http://localhost:8080/health\"}}
";
    let services = stack_services(file);
    for (name, port, path) in [("verbose", 8080, "/health"), ("shell", 3000, "/ready")] {
        let service = named(&services, name);
        assert_eq!(
            service["probe"],
            serde_json::json!({ "port": port, "path": path }),
            "{service}"
        );
        assert_eq!(service["not_carried"], serde_json::json!([]), "{service}");
    }
    for name in ["up", "here", "last", "forever", "words", "assigned"] {
        let service = named(&services, name);
        assert!(service.get("probe").is_none(), "{service}");
        assert_eq!(
            service["not_carried"],
            serde_json::json!(["healthcheck"]),
            "{service}"
        );
    }
}

/// A limit the reader does not read and a deploy would loosen if it dropped it is a key not
/// carried, so the plan blocks at it: `cpu_quota`, `cpu_period` and `cpuset` (the CPU cap),
/// `pids_limit` and `deploy.resources.limits.pids` (the process limit), and
/// `deploy.restart_policy.max_attempts` (the retry count, as `on-failure:3` is).
#[test]
fn limits_a_deploy_would_loosen_are_not_carried() {
    let file = "\
services:
  quota: {image: example.com/a:1, cpu_quota: 50000, cpu_period: 100000}
  pinned: {image: example.com/a:1, cpuset: \"0,1\"}
  pids: {image: example.com/a:1, pids_limit: 100}
  deployed:
    image: example.com/a:1
    deploy:
      resources: {limits: {cpus: \"0.5\", pids: 100}}
      restart_policy: {condition: on-failure, max_attempts: 3}
";
    let services = stack_services(file);
    for (name, expected) in [
        ("quota", serde_json::json!(["cpu_quota", "cpu_period"])),
        ("pinned", serde_json::json!(["cpuset"])),
        ("pids", serde_json::json!(["pids_limit"])),
        (
            "deployed",
            serde_json::json!([
                "deploy.resources.limits.pids",
                "deploy.restart_policy.max_attempts"
            ]),
        ),
    ] {
        let service = named(&services, name);
        assert_eq!(service["not_carried"], expected, "{service}");
    }
    let deployed = named(&services, "deployed");
    assert_eq!(
        (&deployed["cpu_millis"], &deployed["restart"]),
        (&serde_json::json!(500), &serde_json::json!("on_failure")),
        "{deployed}"
    );
}

/// The other limits a deploy would loosen if it dropped them and the protections it would drop are
/// keys not carried too, so the plan blocks at each: a CPU weight or cap (`cpu_shares`,
/// `cpu_count`, `cpu_percent`), a swap limit (`memswap_limit`), a disk limit (`blkio_config`), a
/// storage limit (`storage_opt`), `security_opt` and another runtime (`runtime`, a sandboxing one's
/// isolation). An empty one declares nothing.
#[test]
fn other_limits_and_protections_a_deploy_would_drop_are_not_carried() {
    let file = "\
services:
  cpu: {image: example.com/a:1, cpu_shares: 512, cpu_count: 2, cpu_percent: 50}
  memory: {image: example.com/a:1, mem_limit: 512m, memswap_limit: 1g}
  disk: {image: example.com/a:1, blkio_config: {weight: 300}, storage_opt: {size: 1G}}
  secured: {image: example.com/a:1, security_opt: [\"no-new-privileges:true\"]}
  sandboxed: {image: example.com/a:1, runtime: example-sandbox}
  empty: {image: example.com/a:1, security_opt: [], blkio_config: {}, runtime: \"\"}
";
    let services = stack_services(file);
    for (name, expected) in [
        (
            "cpu",
            serde_json::json!(["cpu_shares", "cpu_count", "cpu_percent"]),
        ),
        ("memory", serde_json::json!(["memswap_limit"])),
        ("disk", serde_json::json!(["blkio_config", "storage_opt"])),
        ("secured", serde_json::json!(["security_opt"])),
        ("sandboxed", serde_json::json!(["runtime"])),
        ("empty", serde_json::json!([])),
    ] {
        let service = named(&services, name);
        assert_eq!(service["not_carried"], expected, "{service}");
    }
    assert_eq!(
        named(&services, "memory")["memory_mib"],
        serde_json::json!(512)
    );
}
