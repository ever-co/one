use std::path::{Path, PathBuf};

use ever_one_resources_api::manifests::ManifestFormat as _;
use ever_one_resources_api::schema::Schema;
use serde_json::{Value, json};

use super::{ComposeFormat, http_check, name_of, tmpfs_mib};

fn fixtures() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../formats/fixtures/compose");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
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

/// The `stack` kind's schema, built as the `resources` plugin builds it (the app kind's with its
/// processes required).
fn stack_schema() -> Schema {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../resources/schema/app.schema.json"),
    )
    .unwrap();
    let mut schema: Value = serde_json::from_str(&text).unwrap();
    schema["required"] = json!(["processes"]);
    schema["properties"]["processes"]["minItems"] = json!(1);
    Schema::compile(schema).unwrap()
}

/// A-H05-8: every one of thirty real-world files imports as a stack the kind accepts, and every
/// key the reader did not map is in the report.
#[test]
fn thirty_real_files_import_as_stacks_with_their_reports() {
    let schema = stack_schema();
    let format = ComposeFormat;
    for (name, text) in fixtures() {
        let doc = Value::String(text.clone());
        assert!(format.accepts(&doc), "{name}");
        let decl = format
            .declare(&doc)
            .unwrap_or_else(|p| panic!("{name}: {p:?}"));
        assert_eq!(decl.resources.len(), 1, "{name}");
        let stack = &decl.resources[0];
        assert_eq!(
            (stack.kind.as_str(), stack.environment.as_str()),
            ("stack", "production")
        );
        let problems = schema.validate(&stack.spec);
        assert!(
            problems.is_empty(),
            "{name}: {problems:?}\n{:#}",
            stack.spec
        );
        // As the import reads it: with no values.
        let read = ever_one_formats::compose::read_yaml_with(
            &text,
            &ever_one_formats::compose::Variables::default(),
        )
        .unwrap();
        for finding in &read.findings {
            assert!(
                decl.notes.iter().any(|n| n.starts_with(&finding.path)),
                "{name}: {} missing from the report",
                finding.path
            );
        }
        // Every service is a process, or the report says it was left out.
        let processes: Vec<&str> = stack.spec["processes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        for service in &read.services {
            let made = name_of(&service.name).unwrap_or_default();
            assert!(
                processes.contains(&made.as_str())
                    || decl.notes.iter().any(|n| {
                        n.starts_with(&format!("services.{}", service.name))
                            && n.ends_with("left out")
                    }),
                "{name}: {} neither a process nor reported",
                service.name
            );
        }
    }
}

#[test]
fn a_stack_maps_images_ports_volumes_probes_and_start_order() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../formats/fixtures/compose/02-ghost-mysql.yml"),
    )
    .unwrap();
    let decl = ComposeFormat.declare(&Value::String(text)).unwrap();
    let spec = &decl.resources[0].spec;
    let ghost = &spec["processes"][0];
    assert_eq!(ghost["name"], "ghost");
    assert_eq!(ghost["image"], "docker.io/library/ghost:5-alpine");
    assert_eq!(
        ghost["ports"],
        json!([{ "name": "p2368", "port": 2368, "protocol": "tcp", "expose": "internal" }])
    );
    assert_eq!(ghost["depends_on"], json!({ "db": "healthy" }));
    assert_eq!(ghost["restart"], "always");
    assert_eq!(
        ghost["mounts"],
        json!([{ "volume": "ghost", "path": "/var/lib/ghost/content", "read_only": false }])
    );
    assert_eq!(
        spec["volumes"],
        json!([{ "name": "ghost" }, { "name": "db" }])
    );
    // The published port is said to stay inside; `version` is obsolete; the MySQL ping check has
    // no HTTP form.
    assert!(
        decl.notes
            .iter()
            .any(|n| n.starts_with("services.ghost.ports"))
    );
    assert!(decl.notes.iter().any(|n| n.starts_with("version")));
    assert!(
        decl.notes
            .iter()
            .any(|n| n.starts_with("services.db.healthcheck"))
    );
}

/// A port written with a variable (spec 083): with an inline default it imports as Compose
/// publishes it when the variable is unset, the report saying the default gave it; with no default,
/// or a required one, nothing is read from it and the report names the entry. The YAML text and
/// the parsed document alike.
#[test]
fn a_port_with_a_variable_imports_from_its_default_or_is_reported() {
    let yaml = |entry: &str| {
        Value::String(format!(
            "services:\n  web:\n    image: nginx:1\n    ports:\n      - \"{entry}\"\n"
        ))
    };
    let parsed =
        |entry: &str| json!({ "services": { "web": { "image": "nginx:1", "ports": [entry] } } });
    for doc in [yaml("${P:-8080}:8080"), parsed("${P:-8080}:8080")] {
        let decl = ComposeFormat.declare(&doc).unwrap();
        let web = &decl.resources[0].spec["processes"][0];
        assert_eq!(
            web["ports"],
            json!([{ "name": "p8080", "port": 8080, "protocol": "tcp", "expose": "internal" }]),
            "{doc}"
        );
        assert!(
            decl.notes
                .iter()
                .any(|n| n == "services.web.ports.0: `P` from the file's default"),
            "{doc}: {:?}",
            decl.notes
        );
        // Published on 8080: said to stay inside the environment, like any published port.
        assert!(
            decl.notes
                .iter()
                .any(|n| n.starts_with("services.web.ports: published host ports")),
            "{doc}: {:?}",
            decl.notes
        );
    }
    // With no value for the host side, the container port the file writes still imports: Compose
    // runs it, published on a port the host picks; the report names the entry.
    for doc in [
        yaml("${P}:8080"),
        parsed("${P}:8080"),
        yaml("${P:?set P}:8080"),
    ] {
        let decl = ComposeFormat.declare(&doc).unwrap();
        let web = &decl.resources[0].spec["processes"][0];
        assert_eq!(
            web["ports"],
            json!([{ "name": "p8080", "port": 8080, "protocol": "tcp", "expose": "internal" }]),
            "{doc}"
        );
        assert!(
            decl.notes
                .iter()
                .any(|n| n.starts_with("services.web.ports.0: `P`")
                    && n.contains("only the container port the file writes (8080) is kept")),
            "{doc}: {:?}",
            decl.notes
        );
        assert!(
            !decl
                .notes
                .iter()
                .any(|n| n.contains("published host ports")),
            "{doc}: {:?}",
            decl.notes
        );
    }
    // A container port with a variable imports none.
    let decl = ComposeFormat.declare(&yaml("8080:${T}")).unwrap();
    let web = &decl.resources[0].spec["processes"][0];
    assert_eq!(web.get("ports"), None, "{web}");
    assert!(
        decl.notes
            .iter()
            .any(|n| n.starts_with("services.web.ports.0: `T`")),
        "{:?}",
        decl.notes
    );
    // A long form whose only variable is its `name` imports as a port written without one does:
    // published, so said to stay inside the environment.
    let doc = Value::String(
        "services:\n  web:\n    image: nginx:1\n    ports:\n      - target: 80\n        published: 8080\n        name: \"${N}\"\n"
            .into(),
    );
    let decl = ComposeFormat.declare(&doc).unwrap();
    let web = &decl.resources[0].spec["processes"][0];
    assert_eq!(
        web["ports"],
        json!([{ "name": "p80", "port": 80, "protocol": "tcp", "expose": "internal" }])
    );
    for said in [
        "services.web.ports.0: `N`",
        "services.web.ports: published host ports",
    ] {
        assert!(
            decl.notes.iter().any(|n| n.starts_with(said)),
            "{said}: {:?}",
            decl.notes
        );
    }
}

#[test]
fn build_only_services_and_host_paths_are_reported_not_dropped() {
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../formats/fixtures/compose/20-django-celery.yml"),
    )
    .unwrap();
    let decl = ComposeFormat.declare(&Value::String(text)).unwrap();
    let names: Vec<&str> = decl.resources[0].spec["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["db", "broker"]);
    for service in ["web", "worker", "beat"] {
        assert!(
            decl.notes
                .iter()
                .any(|n| n.starts_with(&format!("services.{service}.build"))),
            "{service}: {:?}",
            decl.notes
        );
    }
    // A file with nothing to run is refused, with why.
    let none = ComposeFormat
        .declare(&json!({ "services": { "web": { "build": "." } } }))
        .unwrap_err();
    assert!(none[0].message.contains("build"), "{none:?}");
}

#[test]
fn http_checks_become_readiness_probes() {
    let words = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
    assert_eq!(
        http_check(&words("wget -qO- http://localhost:8080/healthz")),
        Some((8080, "/healthz".into()))
    );
    assert_eq!(
        http_check(&words(
            "sh -c curl --fail http://127.0.0.1:3000/api/heartbeat?x=1"
        )),
        Some((3000, "/api/heartbeat".into()))
    );
    assert_eq!(
        http_check(&words("curl http://localhost")),
        Some((80, "/".into()))
    );
    assert_eq!(
        http_check(&words("curl http://db:5432/")),
        None,
        "another host"
    );
    assert_eq!(http_check(&words("pg_isready -U x")), None);
}

#[test]
fn names_are_made_names() {
    assert_eq!(
        name_of("plausible_events_db").as_deref(),
        Some("plausible-events-db")
    );
    assert_eq!(name_of("Web").as_deref(), Some("web"));
    assert_eq!(name_of("1st").as_deref(), Some("st"));
    assert_eq!(name_of("___").as_deref(), None);
}

#[test]
fn only_compose_documents_are_taken() {
    let format = ComposeFormat;
    assert!(format.accepts(&json!({ "services": {} })));
    assert!(!format.accepts(&json!({ "schema_version": 2, "processes": [], "services": {} })));
    assert!(!format.accepts(&json!({ "processes": [] })));
}

#[test]
fn tmpfs_sizes_read_or_are_reported() {
    assert_eq!(tmpfs_mib("64m"), Some(64));
    assert_eq!(tmpfs_mib("1g"), Some(1024));
    assert_eq!(tmpfs_mib("100"), Some(1));
    assert_eq!(tmpfs_mib("99999999999999g"), None, "too large to hold");
    assert_eq!(tmpfs_mib("lots"), None);
    let decl = ComposeFormat
        .declare(&json!({ "services": { "web": {
            "image": "nginx:1",
            "tmpfs": ["/run:size=99999999999999g", "relative/path", "/cache:size=8m"]
        } } }))
        .unwrap();
    let tmpfs = &decl.resources[0].spec["processes"][0]["runtime"]["tmpfs"];
    assert_eq!(
        tmpfs,
        &json!([{ "path": "/run", "size_mib": 64 }, { "path": "/cache", "size_mib": 8 }])
    );
    assert!(
        decl.notes
            .iter()
            .any(|n| n.starts_with("services.web.tmpfs.0") && n.contains("64 MiB")),
        "{:?}",
        decl.notes
    );
    assert!(
        decl.notes
            .iter()
            .any(|n| n.starts_with("services.web.tmpfs.1") && n.ends_with("left out")),
        "{:?}",
        decl.notes
    );
}
