//! A stack read at detection (spec 083 / H62).

use std::path::Path;

use ever_one_build_detect::{Analysis, Budget, MemoryTree, ReadStats, StackFiles};
use ever_one_formats::compose::{MountKind, Source};
use ever_one_preflight_api::{Finding, Level, Next};
use serde_json::json;

use super::{
    FINDINGS_MAX, KEPT_BYTES_MAX, PortValues, SERVICES_MAX, StackRead, of_text, read, read_in_all,
};
use crate::detect::DetectInput;

fn values(pairs: &[(&str, &str)]) -> PortValues {
    PortValues(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    )
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/repos/compose-stack")
            .join(name),
    )
    .unwrap()
}

/// Everything the read keeps, as the detection document holds it.
fn wire(read: &StackRead) -> String {
    serde_json::to_string(&json!({
        "services": read.services,
        "primary": read.primary,
        "findings": read.findings,
    }))
    .unwrap()
}

/// Each service's published and container ports.
fn ports(read: &StackRead, service: &str) -> Vec<(Option<u16>, u16)> {
    read.services
        .iter()
        .find(|s| s.name == service)
        .map_or_default(|s| s.ports.iter().map(|p| (p.published, p.target)).collect())
}

/// Which source gave each variable of a service's `ports`.
fn sources(read: &StackRead, service: &str) -> Vec<(String, Source)> {
    read.services
        .iter()
        .find(|s| s.name == service)
        .map_or_default(|s| {
            s.port_variables
                .iter()
                .map(|v| (v.variable.clone(), v.source))
                .collect()
        })
}

fn codes(read: &StackRead) -> Vec<(&str, &str, Level)> {
    read.findings
        .iter()
        .map(|f| (f.code.as_str(), f.subject.as_str(), f.level))
        .collect()
}

/// The codes of the records of what the detection does not keep whole, which the findings' cap
/// never cuts: six a service can have, then the file's three (the budget's).
const RECORD_CODES: [&str; 9] = [
    "stack.image_dropped",
    "stack.build_dropped",
    "stack.mount_dropped",
    "stack.tmpfs_dropped",
    "stack.volumes_from_dropped",
    "stack.extends_dropped",
    "stack.services_dropped",
    "stack.include_dropped",
    "stack.values_dropped",
];

/// The fixture's stack: `web` built and published on the file's default port, `db` pulled with a
/// volume and no port; `web` is the primary, nothing is said, and no value of the file is kept.
#[test]
fn the_fixtures_stack_reads_its_services_and_its_primary() {
    let read = of_text(
        "compose.yaml",
        &fixture("compose.yaml"),
        &PortValues::default(),
        None,
        Some(fixture(".env.example")),
        None,
    );
    let names: Vec<&str> = read.services.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["web", "db"]);
    assert_eq!(read.primary.as_deref(), Some("web"));
    assert_eq!(codes(&read), []);
    assert_eq!(ports(&read, "web"), [(Some(8080), 8080)]);
    assert_eq!(
        sources(&read, "web"),
        [("WEB_PORT".to_owned(), Source::Default)]
    );
    assert_eq!(ports(&read, "db"), []);
    assert_eq!(read.services[0].environment, ["DATABASE_URL"]);
    assert_eq!(read.services[1].environment, ["POSTGRES_PASSWORD"]);
    assert_eq!(
        read.services[1].volumes[0].source.as_deref(),
        Some("db-data")
    );
    let wire = wire(&read);
    assert!(!wire.contains("postgres://"), "{wire}");
}

/// Main's rule (c), A-H62-6: a literal value the stack file writes (an `environment` entry in
/// either form, a build argument) is never copied: the services keep the names.
#[test]
fn a_literal_value_in_the_stack_file_is_never_kept() {
    let text = "\
services:
  web:
    image: example.com/web:1
    build:
      context: .
      args:
        TOKEN: build-arg-literal-0x62
    ports: [\"8080:8080\"]
    environment:
      KEY: literal-value-0x61
      FROM_HOST:
  worker:
    image: example.com/worker:1
    environment:
      - OTHER=list-literal-0x63
";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(read.services[0].environment, ["FROM_HOST", "KEY"]);
    assert_eq!(read.services[1].environment, ["OTHER"]);
    let wire = wire(&read);
    for value in [
        "literal-value-0x61",
        "build-arg-literal-0x62",
        "list-literal-0x63",
        "TOKEN",
    ] {
        assert!(!wire.contains(value), "{value} in {wire}");
    }
}

/// Main's rule (b): only the names a `ports` entry takes reach the reader, each filled in. A decoy
/// name (one an `environment` takes) and an empty value are dropped: the empty `ADMIN_IP` takes
/// the file's default, as if it had not been given. Neither value nor the decoy's name is shown.
#[test]
fn only_the_ports_names_reach_the_reader() {
    let text = "\
services:
  web:
    image: example.com/web:1
    ports:
      - \"${WEB_PORT}:8080\"
      - \"${ADMIN_IP:-127.0.0.1}:9000:9000\"
    environment:
      DECOY: ${DECOY}
";
    let given = values(&[
        ("WEB_PORT", "9100"),
        ("ADMIN_IP", "  "),
        ("DECOY", "decoy-value-0x64"),
    ]);
    let names = ever_one_formats::compose::read_yaml(text)
        .unwrap()
        .port_variables;
    let passed = given.for_ports(&names);
    assert_eq!(
        passed.keys().map(String::as_str).collect::<Vec<_>>(),
        ["WEB_PORT"]
    );
    let read = of_text("compose.yaml", text, &given, None, None, None);
    assert_eq!(
        ports(&read, "web"),
        [(Some(9100), 8080), (Some(9000), 9000)]
    );
    assert_eq!(
        read.services[0].ports[1].host_ip.as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(
        sources(&read, "web"),
        [
            ("WEB_PORT".to_owned(), Source::Given),
            ("ADMIN_IP".to_owned(), Source::Default),
        ]
    );
    let wire = wire(&read);
    assert!(!wire.contains("decoy-value-0x64"), "{wire}");
    let debug = format!("{given:?}");
    assert!(
        debug.contains("WEB_PORT") && debug.contains("DECOY"),
        "{debug}"
    );
    assert!(
        !debug.contains("9100") && !debug.contains("decoy-value-0x64"),
        "{debug}"
    );
}

/// Main's rule (b): a value that is not a port gives a finding that names the variable and its
/// source, never the value; the entry publishes nothing.
#[test]
fn a_value_that_is_not_a_port_is_named_by_its_variable_never_shown() {
    let text =
        "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:8080\"]\n";
    for bad in ["abc", "99999", "-1"] {
        let read = of_text(
            "compose.yaml",
            text,
            &values(&[("WEB_PORT", bad)]),
            None,
            None,
            None,
        );
        let unresolved: Vec<_> = read
            .findings
            .iter()
            .filter(|f| f.code == "stack.port_unresolved")
            .collect();
        assert_eq!(unresolved.len(), 1, "{bad}: {:?}", read.findings);
        let f = unresolved[0];
        assert_eq!(
            (f.subject.as_str(), f.level, f.next),
            (
                "services.web.ports.0",
                Level::Warning,
                Some(Next::SetPortValues)
            )
        );
        assert!(
            f.fix.contains("`WEB_PORT` from the values given"),
            "{bad}: {}",
            f.fix
        );
        assert_eq!(ports(&read, "web"), [(None, 8080)], "{bad}");
        let wire = wire(&read);
        assert!(!wire.contains(bad), "{bad} in {wire}");
    }
}

/// The order, at every detection: the values given, then `.env`, then the file's default, then
/// the sample file. A detection without values takes the next source; it never has an earlier
/// detection's values, which nothing keeps.
#[test]
fn without_values_a_port_takes_the_next_source() {
    let with_default = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT:-8080}:8080\"]\n";
    let port_of = |text: &str, given: &PortValues, dotenv: Option<&str>, sample: Option<&str>| {
        let read = of_text(
            "compose.yaml",
            text,
            given,
            dotenv.map(str::to_owned),
            sample.map(str::to_owned),
            None,
        );
        (ports(&read, "web"), sources(&read, "web")[0].1)
    };
    let given = values(&[("WEB_PORT", "9100")]);
    assert_eq!(
        port_of(with_default, &given, Some("WEB_PORT=7000\n"), None),
        (vec![(Some(9100), 8080)], Source::Given)
    );
    let none = PortValues::default();
    assert_eq!(
        port_of(with_default, &none, Some("WEB_PORT=7000\n"), None),
        (vec![(Some(7000), 8080)], Source::Dotenv)
    );
    assert_eq!(
        port_of(with_default, &none, None, Some("WEB_PORT=6000\n")),
        (vec![(Some(8080), 8080)], Source::Default)
    );
    let without_default =
        "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:8080\"]\n";
    assert_eq!(
        port_of(without_default, &none, None, Some("WEB_PORT=6000\n")),
        (vec![(Some(6000), 8080)], Source::Sample)
    );
}

/// The primary: the service that publishes the port asked for, else the one that listens on it,
/// else the only one that publishes a port. Several and none asked is a blocker (`pick_port`), and
/// so is a port no service publishes or listens on; with none that publishes, the only service with
/// a port is reached.
#[test]
fn the_primary_is_the_service_that_publishes_the_port() {
    let several = "\
services:
  web:
    image: example.com/web:1
    ports: [\"8080:3000\"]
  admin:
    image: example.com/admin:1
    ports: [\"9000:9000\"]
  db:
    image: example.com/db:1
";
    let at = |text: &str, port: Option<u16>| {
        of_text(
            "compose.yaml",
            text,
            &PortValues::default(),
            None,
            None,
            port,
        )
    };
    let none_asked = at(several, None);
    assert_eq!(none_asked.primary, None);
    assert_eq!(
        codes(&none_asked),
        [("stack.no_primary", "stack", Level::Blocker)]
    );
    assert_eq!(none_asked.findings[0].next, Some(Next::PickPort));
    assert!(
        none_asked.findings[0]
            .fix
            .contains("web (8080→3000), admin (9000→9000)"),
        "{}",
        none_asked.findings[0].fix
    );
    let chosen = at(several, Some(9000));
    assert_eq!(chosen.primary.as_deref(), Some("admin"));
    assert_eq!(codes(&chosen), []);
    let container_port = at(several, Some(3000));
    assert_eq!(container_port.primary.as_deref(), Some("web"));
    assert_eq!(codes(&container_port), []);
    let nowhere = at(several, Some(4000));
    assert_eq!(nowhere.primary, None);
    assert_eq!(
        codes(&nowhere),
        [("stack.port_not_published", "port 4000", Level::Blocker)]
    );
    assert_eq!(nowhere.findings[0].next, Some(Next::PickPort));
    assert!(
        nowhere.findings[0]
            .fix
            .contains("web (8080→3000), admin (9000→9000)"),
        "{}",
        nowhere.findings[0].fix
    );

    let one = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"8080:3000\", \"8443:3443\"]\n  db:\n    image: example.com/db:1\n";
    assert_eq!(at(one, None).primary.as_deref(), Some("web"));
    assert_eq!(at(one, Some(8443)).primary.as_deref(), Some("web"));

    let unpublished =
        "services:\n  worker:\n    image: example.com/worker:1\n    ports: [\"3000\"]\n";
    // The only service with a port, which it listens on.
    let quiet = at(unpublished, None);
    assert_eq!(quiet.primary.as_deref(), Some("worker"));
    assert_eq!(codes(&quiet), []);
    let listening = at(unpublished, Some(3000));
    assert_eq!(listening.primary.as_deref(), Some("worker"));
    assert_eq!(codes(&listening), []);
    assert_eq!(
        codes(&at(unpublished, Some(3001))),
        [("stack.port_not_published", "port 3001", Level::Blocker)]
    );
}

/// What the reader does not map is said (`stack.unsupported`, at its path), but not what it says
/// of an `environment`, whose names the variables step reads; an image reference with credentials
/// is not kept. `db`'s digest is a full one, since an image is kept only as a
/// reference a registry reads (its 16 hex digits were kept before).
#[test]
fn what_the_reader_does_not_map_is_said_and_credentials_are_dropped() {
    let text = "\
include:
  - other.yaml
services:
  web:
    image: user:token-0x66@registry.example.com/web:1
    ports: [\"8080:8080\"]
    environment:
      URL: http://example.com/${PATH_PART}
  db:
    image: postgres@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    extends:
      service: base
";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let said = codes(&read);
    assert!(
        said.contains(&("stack.unsupported", "services.web.image", Level::Warning)),
        "{said:?}"
    );
    assert!(
        said.contains(&("stack.unsupported", "services.db.extends", Level::Warning)),
        "{said:?}"
    );
    assert!(
        said.contains(&("stack.unsupported", "include", Level::Warning)),
        "{said:?}"
    );
    assert!(
        !said
            .iter()
            .any(|(_, subject, _)| subject.contains("environment")),
        "{said:?}"
    );
    assert_eq!(read.services[0].image, None);
    assert_eq!(
        read.services[1].image.as_deref(),
        Some("postgres@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
    );
    let wire = wire(&read);
    assert!(!wire.contains("token-0x66"), "{wire}");
}

/// A stack file that is not one is said, and nothing else is read from it.
#[test]
fn a_stack_file_the_reader_refuses_is_said() {
    let read = of_text(
        "compose.yaml",
        "services: [\n",
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(
        read.services,
        Vec::<ever_one_formats::compose::StackService>::new()
    );
    assert_eq!(
        codes(&read),
        [("stack.unsupported", "compose.yaml", Level::Warning)]
    );
}

fn stack_tree() -> MemoryTree {
    MemoryTree::from_files([
        (
            "compose.yaml".to_owned(),
            b"services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:8080\"]\n"
                .to_vec(),
        ),
        (".env".to_owned(), b"WEB_PORT=7000\n".to_vec()),
        (".env.example".to_owned(), b"WEB_PORT=6000\n".to_vec()),
    ])
}

fn stack_analysis(files_read: usize) -> Analysis {
    Analysis {
        stack_files: Some(StackFiles {
            compose: "compose.yaml".into(),
            dotenv: Some(".env".into()),
            sample: Some(".env.example".into()),
        }),
        read: ReadStats {
            files: files_read,
            ..ReadStats::default()
        },
        ..Analysis::default()
    }
}

/// The stack's files are read within what is left of the detection's budget (40 files in all):
/// with one file left, the stack file is read and `.env` and the sample are said not read; with
/// none, nothing is. A detection that is not a stack reads nothing.
#[tokio::test]
async fn the_stack_is_read_within_what_is_left_of_the_budget() {
    let tree = stack_tree();
    let all = read(
        &tree,
        &stack_analysis(1),
        Budget::default(),
        &PortValues::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ports(&all, "web"), [(Some(7000), 8080)]);
    assert_eq!(codes(&all), []);
    // What the three reads took, which the document's `read` adds to the detector's own.
    assert_eq!((all.read.files, all.read.bytes), (3, 78 + 14 + 14));

    let one_left = read(
        &tree,
        &stack_analysis(39),
        Budget::default(),
        &PortValues::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(ports(&one_left, "web"), [(None, 8080)]);
    assert_eq!(one_left.read.files, 1);
    let said = codes(&one_left);
    assert!(
        said.contains(&("stack.unsupported", ".env", Level::Warning)),
        "{said:?}"
    );
    assert!(
        said.contains(&("stack.unsupported", ".env.example", Level::Warning)),
        "{said:?}"
    );
    assert!(
        one_left
            .findings
            .iter()
            .any(|f| f.subject == ".env" && f.fix.contains("the read budget is spent")),
        "{:?}",
        one_left.findings
    );

    let spent = read(
        &tree,
        &stack_analysis(40),
        Budget::default(),
        &PortValues::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        spent.services,
        Vec::<ever_one_formats::compose::StackService>::new()
    );
    assert_eq!(spent.read.files, 0);
    assert!(
        codes(&spent).contains(&("stack.unsupported", "compose.yaml", Level::Warning)),
        "{:?}",
        spent.findings
    );

    // The detection's own budget, never the default: two files in all, one
    // read by the detector, leaves the stack file alone.
    let small = Budget {
        files: 2,
        ..Budget::default()
    };
    let smaller = read(
        &tree,
        &stack_analysis(1),
        small,
        &PortValues::default(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(smaller.read.files, 1);
    assert_eq!(ports(&smaller, "web"), [(None, 8080)]);

    let app = Analysis::default();
    assert!(
        read(&tree, &app, Budget::default(), &PortValues::default(), None)
            .await
            .unwrap()
            .is_none()
    );
}

/// Main's rule (b): the values are never serialized, so the flow's stored input (and what is
/// read back from it) has none; `Debug` names them only.
#[test]
fn the_values_are_never_serialized_and_shown_by_name_only() {
    let input: DetectInput = serde_json::from_value(json!({
        "repository": "fake:acme/shop",
        "port_values": { "WEB_PORT": "port-value-0x65" },
    }))
    .unwrap();
    assert_eq!(
        input.port_values,
        values(&[("WEB_PORT", "port-value-0x65")])
    );
    let stored = serde_json::to_value(&input).unwrap();
    assert!(stored.get("port_values").is_none(), "{stored}");
    assert!(!stored.to_string().contains("0x65"), "{stored}");
    let debug = format!("{input:?}");
    assert!(
        debug.contains("WEB_PORT") && !debug.contains("0x65"),
        "{debug}"
    );
    let back: DetectInput = serde_json::from_value(stored).unwrap();
    assert_eq!(back.port_values, PortValues::default());
}

/// Main's rule (b): the input is asked as a secret field is: write-only, as a create's `values`
/// is, so the assistant is not offered it (and a call of its that gives it is refused), and picks
/// the stack's service with `port`. MCP lists an action's whole schema, so an MCP caller can give
/// them, as it gives a create's `values`.
#[test]
fn the_values_are_asked_as_a_secret_field_is() {
    let schema = json!({ "type": "object", "properties": crate::detect::input_properties() });
    assert_eq!(schema["properties"]["port_values"]["writeOnly"], true);
    let offered = ever_one_plugin_api::schema::offered_schema(&schema).unwrap();
    assert!(
        offered["properties"].get("port_values").is_none(),
        "{offered}"
    );
    assert!(offered["properties"].get("port").is_some(), "{offered}");
    assert!(ever_one_plugin_api::schema::carries_write_only(
        &schema,
        &json!({ "repository": "fake:acme/shop", "port_values": { "WEB_PORT": "9100" } })
    ));
    assert!(!ever_one_plugin_api::schema::carries_write_only(
        &schema,
        &json!({ "repository": "fake:acme/shop", "port": 9100 })
    ));
}

/// A stack file the reader refuses for one of its values (an integer past 64
/// bits, a core tag that does not fit) is said without that value: the finding names the rule,
/// and no field of the read holds the literal.
#[test]
fn a_stack_file_refused_for_a_value_never_quotes_it() {
    for (text, literal, rule) in [
        (
            "services:\n  web:\n    image: example.com/web:1\n    environment: {PAYMENT_KEY: 123456789012345678901234}\n",
            "123456789012345678901234",
            "an integer past 64 bits",
        ),
        (
            "services:\n  web:\n    image: example.com/web:1\n    environment: {PAYMENT_KEY: !!int payment-literal-0x70}\n",
            "payment-literal-0x70",
            "tags a value as an integer",
        ),
    ] {
        let read = of_text(
            "compose.yaml",
            text,
            &PortValues::default(),
            None,
            None,
            None,
        );
        assert_eq!(
            read.services,
            Vec::<ever_one_formats::compose::StackService>::new()
        );
        assert_eq!(
            codes(&read),
            [("stack.unsupported", "compose.yaml", Level::Warning)]
        );
        assert!(
            read.findings[0].fix.contains(rule),
            "{}",
            read.findings[0].fix
        );
        let wire = wire(&read);
        assert!(!wire.contains(literal), "{literal} in {wire}");
    }
}

/// A small file says a bounded document. 70 services merging 200 keys the
/// reader does not map (14,000 of them, through one anchor), and one with 100 ports: at most
/// [`SERVICES_MAX`] services, 64 ports each, and [`FINDINGS_MAX`] findings then one that says how
/// many more; a service's findings are said once, as `stack.*` findings, never again in it. And
/// each text a service keeps is bounded, a long one aliased everywhere cut and one holding a
/// control character not kept. Each service whose long mount is not kept has it recorded
/// (`stack.mount_dropped`), on top of the capped findings, and its long image
/// (`stack.image_dropped`).
#[test]
fn a_hostile_stack_file_says_a_bounded_document() {
    let keys: Vec<String> = (0..200).map(|i| format!("  k{i}: 1\n")).collect();
    // Every service names one long text, through one anchor, as its image, a
    // mount, an `environment` name, an `env_file` and a dependency, and one that holds a control
    // character.
    let services: Vec<String> = (0..70)
        .map(|i| {
            format!(
                "  s{i}:\n    <<: *many\n    image: *big\n    volumes: [\"./data:/var/lib/s\", *big]\n    environment: [*big, *bell, OK]\n    env_file: [*big]\n    depends_on: [*big, web]\n"
            )
        })
        .collect();
    let ports: Vec<String> = (0..100).map(|i| format!("\"{}:80\"", 10_000 + i)).collect();
    let text = format!(
        "x-big: &big \"{}\"\nx-bell: &bell \"A\\aB\"\nx-many: &many\n{}services:\n  web:\n    image: example.com/web:1\n    ports: [{}]\n{}",
        // Over the 1 KiB bound, and 350 aliases of it stay within the reader's alias bounds.
        "b".repeat(1_500),
        keys.concat(),
        ports.join(", "),
        services.concat()
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        Some(10_000),
    );
    assert_eq!(read.services.len(), SERVICES_MAX);
    assert_eq!(read.services[0].ports.len(), 64);
    assert_eq!(read.primary.as_deref(), Some("web"));
    let (recorded, listed): (Vec<_>, Vec<_>) = read
        .findings
        .iter()
        .partition(|f| RECORD_CODES.contains(&f.code.as_str()));
    assert_eq!(listed.len(), FINDINGS_MAX + 1, "{listed:?}");
    // 63 services' long mounts and long images, and the 7 services past the cap, on top.
    assert_eq!(recorded.len(), 2 * (SERVICES_MAX - 1) + 1, "{recorded:?}");
    let gone = |f: &&Finding| f.subject == "services" && f.fix.starts_with("7 of the 71 ");
    assert!(recorded.iter().any(gone), "{recorded:?}");
    let last = listed[FINDINGS_MAX];
    assert_eq!(last.subject, "stack");
    assert!(last.fix.contains("more findings"), "{}", last.fix);
    let said = |subject: &str, part: &str| {
        read.findings
            .iter()
            .any(|f| f.subject == subject && f.fix.contains(part))
    };
    assert!(said("services", "71 services"), "{:?}", read.findings);
    assert!(said("services.web", "100 ports"), "{:?}", read.findings);
    let doc = serde_json::to_value(&read.services).unwrap();
    for service in doc.as_array().unwrap() {
        assert!(service.get("findings").is_none(), "{service}");
        assert!(service.get("unresolved_ports").is_none(), "{service}");
    }
    // A text longer than its bound (a name 64 bytes, a path or
    // a reference 1 KiB) or holding a control character is not kept, never a part of it; a
    // dependency that is not a service read is not kept; and each is said, at the service.
    for service in &read.services[1..] {
        assert_eq!(service.image, None);
        assert_eq!(service.environment, ["OK"]);
        assert!(service.env_files.is_empty(), "{:?}", service.env_files);
        let after: Vec<&String> = service.depends_on.iter().map(|d| &d.service).collect();
        assert_eq!(after, ["web"]);
        let targets: Vec<&str> = service.volumes.iter().map(|m| m.target.as_str()).collect();
        assert_eq!(targets, ["/var/lib/s"]);
    }
    let doc = serde_json::to_string(&read.services).unwrap();
    assert!(
        !doc.contains("\\u0007") && !doc.contains('\u{7}'),
        "a control character is kept"
    );
    assert!(
        !doc.contains(&"b".repeat(65)),
        "a part of a text longer than its bound is kept"
    );
    let s0: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.subject.starts_with("services.s0."))
        .map(|f| f.subject.as_str())
        .collect();
    for key in ["image", "volumes", "environment", "env_file", "depends_on"] {
        assert!(
            s0.contains(&format!("services.s0.{key}").as_str()),
            "{key}: {s0:?}"
        );
    }
    // The `environment` names: one holds a control character and one is too long, each said.
    let environment: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.subject == "services.s0.environment")
        .map(|f| f.fix.as_str())
        .collect();
    assert_eq!(environment.len(), 2, "{environment:?}");
    assert!(
        environment[0].contains("control, format or invisible"),
        "{environment:?}"
    );
    assert!(
        environment[1].contains("longer than 64 bytes"),
        "{environment:?}"
    );
    // The document is bounded: 64 services, each with its texts within their bounds.
    let wire = wire(&read);
    assert!(wire.len() < 320 * 1024, "{} bytes", wire.len());
}

/// A service the file
/// declares and the detection does not keep (a name Compose does not read, one past
/// [`SERVICES_MAX`]) is recorded at `services` (`stack.services_dropped`), with how many of how
/// many and no name, so a deploy's plan blocks on it rather than deploy part of the stack. A
/// file whose every service is kept has no record.
#[test]
fn a_service_the_detection_does_not_keep_is_recorded() {
    let services: Vec<String> = (0..=SERVICES_MAX)
        .map(|i| format!("  s{i}:\n    image: example.com/s:1\n"))
        .collect();
    let text = format!(
        "services:\n  \"we b\":\n    image: example.com/w:1\n{}",
        services.concat()
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(read.services.len(), SERVICES_MAX);
    let records: Vec<&Finding> = read
        .findings
        .iter()
        .filter(|f| f.code == "stack.services_dropped")
        .collect();
    assert_eq!(records.len(), 1, "{:?}", read.findings);
    let record = records[0];
    assert_eq!(
        (record.subject.as_str(), record.level),
        ("services", Level::Warning)
    );
    assert!(
        record
            .fix
            .starts_with("2 of the 66 services the file declares are not kept"),
        "{}",
        record.fix
    );
    for name in ["we b", "s64"] {
        assert!(!record.fix.contains(name), "{name}: {}", record.fix);
    }
    // The control: every service kept, no record.
    let read = of_text(
        "compose.yaml",
        "services:\n  web:\n    image: example.com/w:1\n",
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert!(
        read.findings
            .iter()
            .all(|f| f.code != "stack.services_dropped"),
        "{:?}",
        read.findings
    );
}

/// The findings show the file's text as `ever-one-yaml` shows it in a refusal
/// (escaped, at most 64 characters a segment), never raw: a service name with an escape and a
/// bidi control, one too long, a key too long, and the file's own message for a required port
/// variable. A name Compose does not read is not read.
#[test]
fn the_findings_show_the_files_text_as_ever_one_yaml_shows_it() {
    let long_key = "k".repeat(300);
    let long_name = "n".repeat(100);
    let text = format!(
        "services:\n  \"a\\e[31m\\u202Eb\":\n    image: example.com/a:1\n  {long_name}:\n    image: example.com/n:1\n  web:\n    image: example.com/web:1\n    {long_key}: 1\n    ports: [\"${{P:?set \\u202E it}}:80\"]\n"
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let names: Vec<&str> = read.services.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["web"]);
    let subjects: Vec<&str> = read.findings.iter().map(|f| f.subject.as_str()).collect();
    assert!(
        subjects.contains(&"services.a\\u{1b}[31m\\u{202e}b"),
        "{subjects:?}"
    );
    let cut_name = format!("services.{}…", "n".repeat(64));
    assert!(subjects.contains(&cut_name.as_str()), "{subjects:?}");
    let cut_key = format!("services.web.{}…", "k".repeat(64));
    assert!(subjects.contains(&cut_key.as_str()), "{subjects:?}");
    let required = read
        .findings
        .iter()
        .find(|f| f.code == "stack.port_unresolved")
        .unwrap();
    assert!(
        required.fix.contains("(the file says: set \\u{202e} it)"),
        "{}",
        required.fix
    );
    for f in &read.findings {
        for text in [&f.subject, &f.fix] {
            assert!(
                !text.contains('\u{1b}') && !text.contains('\u{202e}'),
                "{text:?}"
            );
            assert!(!text.contains(&"k".repeat(65)), "{text}");
            assert!(!text.contains(&"n".repeat(65)), "{text}");
        }
    }
}

/// A build is kept only
/// when its context is a path in the repository and its Dockerfile one from the context
/// (`[A-Za-z0-9._/-]+`, relative, no `//`, no `..` past the repository's root). Every other
/// context is dropped with the build, said at the service's `build`: each remote address
/// (`a` to `q`, among them a `@` in a query, `h`, and a token in the user,
/// `b`), the token-only user with no `://` (`r`), a Windows path (`s`), a `..` past the
/// root (`t`), a local directory holding a `@` (`d`), an absolute Dockerfile (`w`) and one that
/// climbs out (`y`). No part of a remote address is kept, scheme and host included
/// ([`REMOTE_SECRETS`]); the paths in the repository are kept as written (`u`, `v`, `x`).
#[test]
fn a_build_is_kept_only_from_a_path_in_the_repository() {
    let read = of_text(
        "compose.yaml",
        REMOTE_CONTEXTS,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let contexts: Vec<(&str, Option<&str>)> = read
        .services
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.build.as_ref().map(|b| b.context.as_str()),
            )
        })
        .collect();
    let dropped = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "m", "n", "o", "p", "q", "r", "s",
        "t", "w", "y",
    ];
    let mut want: Vec<(&str, Option<&str>)> = dropped.iter().map(|s| (*s, None)).collect();
    want.extend([
        ("u", Some("./web")),
        ("v", Some("web/app")),
        ("x", Some(".")),
    ]);
    want.sort_unstable();
    assert_eq!(contexts, want);
    let v = read.services.iter().find(|s| s.name == "v").unwrap();
    assert_eq!(
        v.build.as_ref().and_then(|b| b.dockerfile.as_deref()),
        Some("docker/Dockerfile")
    );
    let not_paths: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.fix.contains("is not a path in this repository"))
        .map(|f| f.subject.as_str())
        .collect();
    let subjects: Vec<String> = dropped
        .iter()
        .map(|s| format!("services.{s}.build"))
        .collect();
    assert_eq!(not_paths, subjects);
    // And each is recorded at its service.
    let recorded: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.code == "stack.build_dropped")
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(recorded, subjects);
    for f in read.findings.iter().filter(|f| {
        f.code != "stack.build_dropped"
            && f.subject
                .rsplit_once('.')
                .is_some_and(|(_, key)| key == "build")
    }) {
        assert_eq!(f.code, "stack.unsupported");
        assert!(
            f.fix
                .contains("A stack is built from the repository's directories"),
            "{}",
            f.fix
        );
    }
    assert!(
        !read
            .findings
            .iter()
            .any(|f| ["services.u", "services.v", "services.x"]
                .iter()
                .any(|kept| f.subject.starts_with(kept))),
        "{:?}",
        codes(&read)
    );
    let services = serde_json::to_string(&read.services).unwrap();
    for part in ["://", "@", "example", "work", "etc"] {
        assert!(!services.contains(part), "{part} in {services}");
    }
    let wire = wire(&read);
    for token in REMOTE_SECRETS {
        assert!(!wire.contains(token), "{token} in {wire}");
    }
}

/// The stack file of [`a_build_is_kept_only_from_a_path_in_the_repository`]: a service per
/// context, each written as a stack file may write it.
const REMOTE_CONTEXTS: &str = "
services:
  a:
    build: https://user:token-0x6a@example.com/org/a.git#main
  b:
    build:
      context: https://token-0x6b@example.com/org/b.git
  c:
    build: deploy-0x6c@example.com:org/c.git
  d:
    build: ./d@2
  e:
    build: https://example.com/api/v4/projects/1/repository/archive.tar.gz?private_token=token-0x6e
  f:
    build:
      context: https://bucket.example.com/ctx.tar.gz?credential=cred-0x6f&signature=sig-0x6f&expires=1
  g:
    build: https://user:pass/word-0x70@example.com/org/g.git
  h:
    build: https://example.com/api/v4/projects/1/repository/archive.tar.gz?author=dev@example.org&private_token=token-0x71
  i:
    build: https://[::1]:8443/org/i.git
  j:
    build: deploy:tok-0x73@example.com://org/j.git
  k:
    build: git-0x74@[::1]:org/k.git
  m:
    build: https://user-0x75@example.com:99999/org/m.git
  n:
    build: https://tok-0x76/rest@example.com/org/n.git
  o:
    build: oauth2:tok-0x77@example.com/org/o.git
  p:
    build: https://deploy:48213/x@example.com/p.git
  q:
    build: https://tok-0x79?rest@example.com/org/q.git
  r:
    build: tok-0x80@example.com/org/r.git
  s:
    build: C:\\work\\app
  t:
    build: ../../etc
  u:
    build: ./web
  v:
    build:
      context: web/app
      dockerfile: docker/Dockerfile
  w:
    build:
      context: ./w
      dockerfile: /etc/Dockerfile
  x:
    build: .
  y:
    build:
      context: ./y
      dockerfile: ../../Dockerfile
";

/// What a remote build context of [`a_build_is_kept_only_from_a_path_in_the_repository`] may
/// carry and the detection document never holds: a user, a token, a password, a query, a path.
const REMOTE_SECRETS: [&str; 20] = [
    "token-0x6a",
    "token-0x6b",
    "deploy-0x6c",
    "user:",
    "private_token",
    "token-0x6e",
    "cred-0x6f",
    "sig-0x6f",
    "word-0x70",
    "org/a.git",
    "dev@",
    "token-0x71",
    "tok-0x73",
    "git-0x74",
    "user-0x75",
    "tok-0x76",
    "tok-0x77",
    "48213",
    "tok-0x79",
    "tok-0x80",
];

/// A path the stack file names climbs from the file's directory as
/// far as the repository's root and no further, and a Dockerfile from its context. A bind mount
/// whose source is not a path in the repository (outside it, absolute, in a home directory, a
/// remote address in the long form) is kept without its source, so a deploy still sees a bind
/// mount, said by count; one in the repository and a named volume are kept as written.
#[test]
fn a_path_stays_in_the_repository() {
    let text = "services:
  a:
    build: ../shared
  b:
    build: ../../etc
  c:
    build:
      context: ./c
      dockerfile: ../../Dockerfile
  d:
    build:
      context: ./d
      dockerfile: ../../../Dockerfile
  e:
    image: example.com/e:1
    volumes:
      - ./data:/data
      - ../up:/up
      - ../../out:/out
      - /var/run/docker.sock:/var/run/docker.sock
      - ~/cache:/cache
      - named:/named
      - type: bind
        source: tok-0x81@example.com/x
        target: /long
";
    let read = of_text(
        "apps/compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let contexts: Vec<(&str, Option<&str>)> = read
        .services
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                s.build.as_ref().map(|b| b.context.as_str()),
            )
        })
        .collect();
    assert_eq!(
        contexts,
        [
            ("a", Some("../shared")),
            ("b", None),
            ("c", Some("./c")),
            ("d", None),
            ("e", None)
        ]
    );
    let e = read.services.iter().find(|s| s.name == "e").unwrap();
    let mounts: Vec<(MountKind, Option<&str>, &str)> = e
        .volumes
        .iter()
        .map(|m| (m.kind, m.source.as_deref(), m.target.as_str()))
        .collect();
    assert_eq!(
        mounts,
        [
            (MountKind::Bind, Some("./data"), "/data"),
            (MountKind::Bind, Some("../up"), "/up"),
            (MountKind::Bind, None, "/out"),
            (MountKind::Bind, None, "/var/run/docker.sock"),
            (MountKind::Bind, None, "/cache"),
            (MountKind::Volume, Some("named"), "/named"),
            (MountKind::Bind, None, "/long"),
        ]
    );
    assert_eq!(
        codes(&read),
        [
            ("stack.no_primary", "stack", Level::Warning),
            ("stack.unsupported", "services.b.build", Level::Warning),
            ("stack.unsupported", "services.d.build", Level::Warning),
            ("stack.unsupported", "services.e.volumes", Level::Warning),
            // A service left with nothing to run once its build is not kept.
            ("stack.unsupported", "services.b", Level::Warning),
            ("stack.unsupported", "services.d", Level::Warning),
            // Each build not kept, recorded at its service.
            ("stack.build_dropped", "services.b.build", Level::Warning),
            ("stack.build_dropped", "services.d.build", Level::Warning),
        ]
    );
    assert!(
        read.findings[3]
            .fix
            .starts_with("4 of the service's bind mounts"),
        "{}",
        read.findings[3].fix
    );
    let wire = wire(&read);
    for part in ["tok-0x81", "~/cache", "../../out", "../../etc"] {
        assert!(!wire.contains(part), "{part} in {wire}");
    }
}

/// A port's protocol and host address are read as interpolated
/// ones are (`tcp` or `udp`; an IP address, bracketed or not, or none), in printable ASCII. A port
/// whose protocol holds a letter outside ASCII is not kept, said as such; one whose protocol or
/// host address Compose does not read is not kept, said by count; the others are kept.
#[test]
fn a_ports_protocol_and_host_address_are_read_as_compose_reads_them() {
    let text = "services:
  web:
    image: example.com/web:1
    ports:
      - \"8080:80\"
      - \"127.0.0.1:8081:81/udp\"
      - \"[::1]:8082:82\"
      - \"8083:83/tc\u{301}p\"
      - \"8084:84/sctp\"
      - target: 85
        published: 8085
        host_ip: localhost
";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(
        ports(&read, "web"),
        [(Some(8080), 80), (Some(8081), 81), (Some(8082), 82)]
    );
    let web = &read.services[0];
    assert_eq!(web.ports[1].protocol, "udp");
    assert_eq!(web.ports[2].host_ip.as_deref(), Some("::1"));
    let said: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.subject == "services.web.ports")
        .map(|f| f.fix.as_str())
        .collect();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].starts_with("1 of") && said[0].contains("outside printable ASCII"),
        "{}",
        said[0]
    );
    assert!(
        said[1].starts_with("2 of") && said[1].contains("other than `tcp` or `udp`"),
        "{}",
        said[1]
    );
    let wire = wire(&read);
    for part in ["sctp", "localhost", "tc\u{301}p"] {
        assert!(!wire.contains(part), "{part} in {wire}");
    }
}

/// An image is kept only as an image reference, in the registries
/// contract's grammar (`[host[:port]/]path[:tag][@algorithm:hex]`, lowercase path parts), not by
/// a check for credentials that looks for a `@` before a first `/`, which would keep a scheme with
/// a user and a token (`a`) and a user and a token with no `/` (`b`). A digest (`c`), a
/// registry with a port (`d`), a Docker Hub name (`i`) and a registry path with a tag (`j`) are
/// kept as written. A variable stays as before (`e`, `f`): the reader keeps it as written and says
/// it is not interpolated, and the image is kept with the variable's name only. A default is a
/// literal of the file, which may be a credential (`g`), and an uppercase path part is not one a
/// registry reads (`h`): each image is dropped, said at its `image` without quoting it. An
/// escaped `$${TAG}` is the literal text `${TAG}`, which no reference holds, in an image with no
/// variable (`k`, which the reader reads as `example.com/app:${TAG}`) and in one with a variable
/// (`l`, kept as written): neither is kept.
#[test]
fn an_image_is_kept_only_as_an_image_reference() {
    let digest = format!("sha256:{}", "0123456789abcdef".repeat(4));
    let text = format!(
        "services:
  a:
    image: https://deploy:tok-0x83@registry.example.com/app:1
  b:
    image: deploy:tok-0x84@registry.example.com
  c:
    image: ghcr.io/a/b@{digest}
  d:
    image: localhost:5000/x:1
  e:
    image: ${{IMAGE}}
  f:
    image: example.com/app:${{TAG}}
  g:
    image: ${{IMAGE:-deploy:tok-0x86@registry.example.com/app:1}}
  h:
    image: example.com/App:1
  i:
    image: postgres:17
  j:
    image: registry.example.com:5000/team/app:1.2
  k:
    image: example.com/app:$${{TAG}}
  l:
    image: ${{REGISTRY}}/app:$${{TAG}}
"
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let c = format!("ghcr.io/a/b@{digest}");
    let images: Vec<(&str, Option<&str>)> = read
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.image.as_deref()))
        .collect();
    assert_eq!(
        images,
        [
            ("a", None),
            ("b", None),
            ("c", Some(c.as_str())),
            ("d", Some("localhost:5000/x:1")),
            ("e", Some("${IMAGE}")),
            ("f", Some("example.com/app:${TAG}")),
            ("g", None),
            ("h", None),
            ("i", Some("postgres:17")),
            ("j", Some("registry.example.com:5000/team/app:1.2")),
            ("k", None),
            ("l", None),
        ]
    );
    let not_images: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.fix.starts_with("The image is not an image reference"))
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(
        not_images,
        [
            "services.a.image",
            "services.b.image",
            "services.g.image",
            "services.h.image",
            "services.k.image",
            "services.l.image",
        ]
    );
    // A variable: the reader's word that it is not interpolated.
    for subject in ["services.e.image", "services.f.image"] {
        assert!(
            read.findings
                .iter()
                .any(|f| f.subject == subject && f.fix.contains("kept as written")),
            "{subject}: {:?}",
            codes(&read)
        );
    }
    let wire = wire(&read);
    for part in [
        "tok-0x83",
        "tok-0x84",
        "tok-0x86",
        "deploy:",
        "https:",
        "example.com/App",
    ] {
        assert!(!wire.contains(part), "{part} in {wire}");
    }
}

/// An image with a variable's default is kept, as written, when it
/// is an image reference read both ways, each variable as a letter and each default in its place:
/// `:-` (`m`) and `-` with an empty default (`p`). A default that is not one (`n`, a user and a
/// token), a `:?` (`o`) or `:+` (`q`) modifier and a nested variable (`r`) still drop it, said at
/// its `image` without quoting it. So do an unclosed brace (`s`, which
/// a scan to the end of the text would read as a default that is a reference), a bare `?` (`t`)
/// or `+` (`u`), a `$$` inside a default (`v`) and a `:?` whose message holds a `-` (`w`, which
/// splits the name before the `-` as `A:?must`).
#[test]
fn an_image_with_a_default_is_kept_only_as_a_reference_both_ways() {
    let text = "services:
  m:
    image: \"${REGISTRY:-registry.example.com/acme}/web:1\"
  n:
    image: \"${X:-deploy:tok-0x87@registry.example.com/app}\"
  o:
    image: \"${X:?err}\"
  p:
    image: \"${DOCKER_REGISTRY-}webapi\"
  q:
    image: \"${X:+example.com/app:1}\"
  r:
    image: \"${A:-${B}}/app:1\"
  s:
    image: \"${A:-example.com/app\"
  t:
    image: \"${A?x}\"
  u:
    image: \"${A+x}\"
  v:
    image: \"${A:-$$x}\"
  w:
    image: \"${A:?must-be-set}\"
";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let images: Vec<(&str, Option<&str>)> = read
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.image.as_deref()))
        .collect();
    assert_eq!(
        images,
        [
            ("m", Some("${REGISTRY:-registry.example.com/acme}/web:1")),
            ("n", None),
            ("o", None),
            ("p", Some("${DOCKER_REGISTRY-}webapi")),
            ("q", None),
            ("r", None),
            ("s", None),
            ("t", None),
            ("u", None),
            ("v", None),
            ("w", None),
        ]
    );
    let not_images: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.fix.starts_with("The image is not an image reference"))
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(
        not_images,
        [
            "services.n.image",
            "services.o.image",
            "services.q.image",
            "services.r.image",
            "services.s.image",
            "services.t.image",
            "services.u.image",
            "services.v.image",
            "services.w.image",
        ]
    );
    for subject in ["services.m.image", "services.p.image"] {
        assert!(
            read.findings
                .iter()
                .any(|f| f.subject == subject && f.fix.contains("kept as written")),
            "{subject}: {:?}",
            codes(&read)
        );
    }
    let wire = wire(&read);
    for part in ["tok-0x87", "deploy:"] {
        assert!(!wire.contains(part), "{part} in {wire}");
    }
}

/// An `env_file` is a path from the stack file's directory, which a
/// deploy may read from the checkout, so it is kept only when it is a path in the repository (the
/// grammar of `within`). One past the root, an absolute one and one with a `@` are not
/// kept, said by count at the service's `env_file` without quoting them; `./.env` and
/// `config/app.env` are kept.
#[test]
fn an_env_file_is_kept_only_from_a_path_in_the_repository() {
    let text = "services:
  web:
    image: example.com/web:1
    env_file:
      - ../../../../etc/passwd
      - /run/secrets/x
      - tok-0x87@example.com/x.env
      - ./.env
      - config/app.env
";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(read.services[0].env_files, ["./.env", "config/app.env"]);
    let said: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.subject == "services.web.env_file")
        .map(|f| f.fix.as_str())
        .collect();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with("3 of the service's `env_file`s are not a path in this repository"),
        "{}",
        said[0]
    );
    let wire = wire(&read);
    for part in ["etc/passwd", "run/secrets", "tok-0x87"] {
        assert!(!wire.contains(part), "{part} in {wire}");
    }
}

/// A build or a mount a service declares and the detection does not
/// keep is recorded at the service, whatever left it out (`stack.build_dropped` at its `build`,
/// `stack.mount_dropped` at its `volumes` with how many), so a deploy's plan blocks on it: a mount
/// whose target holds a hidden character (`a`), the mount past the 256 a service keeps (`b`), a long
/// form with no `target` and `volumes` that is not a list, which the reader cannot read and says
/// (`c`, `d`), and a build from outside the repository (`e`). A bind mount kept without its source
/// is not a mount left out (`f`), nor are the mounts of a service that keeps them all (`g`).
#[test]
fn what_a_service_declares_and_the_detection_does_not_keep_is_recorded() {
    let many: Vec<String> = (0..257).map(|i| format!("\"m{i}:/m{i}\"")).collect();
    let text = format!(
        "services:
  a:
    image: example.com/a:1
    volumes:
      - /var/run/docker.sock:/x\u{200b}y
      - data:/data
  b:
    image: example.com/b:1
    volumes: [{}]
  c:
    image: example.com/c:1
    volumes:
      - type: bind
        source: ./up
      - ./kept:/kept
  d:
    image: example.com/d:1
    volumes: ./d:/d
  e:
    build: ../e
    image: example.com/e:1
  f:
    image: example.com/f:1
    volumes: [\"/var/run/docker.sock:/sock\"]
  g:
    image: example.com/g:1
    volumes: [\"data:/data\"]
",
        many.join(", ")
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let recorded: Vec<(&str, &str, Level)> = codes(&read)
        .into_iter()
        .filter(|(code, _, _)| ["stack.build_dropped", "stack.mount_dropped"].contains(code))
        .collect();
    assert_eq!(
        recorded,
        [
            ("stack.mount_dropped", "services.a.volumes", Level::Warning),
            ("stack.mount_dropped", "services.b.volumes", Level::Warning),
            ("stack.mount_dropped", "services.c.volumes", Level::Warning),
            ("stack.mount_dropped", "services.d.volumes", Level::Warning),
            ("stack.build_dropped", "services.e.build", Level::Warning),
        ]
    );
    let counts: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.code == "stack.mount_dropped")
        .map(|f| f.fix.split(" are not kept").next().unwrap_or_default())
        .collect();
    assert_eq!(
        counts,
        [
            "1 of the 2 mounts the service declares",
            "1 of the 257 mounts the service declares",
            "1 of the 2 mounts the service declares",
            "1 of the 1 mounts the service declares",
        ]
    );
    // The reader says each mount it cannot read, at its path.
    let said = codes(&read);
    for subject in ["services.c.volumes.0", "services.d.volumes"] {
        assert!(
            said.contains(&("stack.unsupported", subject, Level::Warning)),
            "{subject}: {said:?}"
        );
    }
    let kept: Vec<(&str, usize)> = read
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.volumes.len()))
        .collect();
    assert_eq!(
        kept,
        [
            ("a", 1),
            ("b", 256),
            ("c", 1),
            ("d", 0),
            ("e", 0),
            ("f", 1),
            ("g", 1)
        ]
    );
    assert_eq!(read.services[5].volumes[0].source, None);
}

/// A port a service listens on (its entry's published side
/// gave no port) reaches it; an entry whose variables gave no port at all makes a port no
/// service takes ask for their values (`set_port_values`); a published range takes each of its
/// ports; a value with spaces around it is the port; two services that take the port asked for
/// are the first, said.
#[test]
fn a_port_reaches_the_service_that_takes_it() {
    let at = |text: &str, given: &PortValues, port: Option<u16>| {
        of_text("compose.yaml", text, given, None, None, port)
    };
    let none = PortValues::default();
    let unset = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:8080\"]\n  db:\n    image: example.com/db:1\n";
    let listened = at(unset, &none, Some(8080));
    assert_eq!(listened.primary.as_deref(), Some("web"));
    assert_eq!(
        codes(&listened),
        [(
            "stack.port_unresolved",
            "services.web.ports.0",
            Level::Warning
        )]
    );

    let unknown = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:${WEB_TARGET}\"]\n";
    let asked = at(unknown, &none, Some(8080));
    assert_eq!(asked.primary, None);
    let blocker = asked
        .findings
        .iter()
        .find(|f| f.code == "stack.port_not_published")
        .unwrap();
    assert_eq!(blocker.next, Some(Next::SetPortValues));
    assert!(
        blocker.fix.contains("`services.web.ports.0`") && blocker.fix.contains("`port_values`"),
        "{}",
        blocker.fix
    );

    let range = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"8000-8010:8000-8010\"]\n  admin:\n    image: example.com/admin:1\n    ports: [\"9000:9000\"]\n";
    let ranged = at(range, &none, Some(8005));
    assert_eq!(ranged.primary.as_deref(), Some("web"));
    assert_eq!(codes(&ranged), []);

    let padded = at(unset, &values(&[("WEB_PORT", " 9123 ")]), None);
    assert_eq!(ports(&padded, "web"), [(Some(9123), 8080)]);
    assert_eq!(codes(&padded), []);

    let shared = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"127.0.0.1:8080:80\"]\n  admin:\n    image: example.com/admin:1\n    ports: [\"127.0.0.2:8080:81\"]\n";
    let first = at(shared, &none, Some(8080));
    assert_eq!(first.primary.as_deref(), Some("web"));
    assert_eq!(
        codes(&first),
        [("stack.port_shared", "port 8080", Level::Warning)]
    );
    assert!(
        first.findings[0].fix.contains("web, admin"),
        "{}",
        first.findings[0].fix
    );
}

/// A service with neither an image nor a build is said: Compose does not run
/// it, and neither does a deploy.
#[test]
fn a_service_with_neither_an_image_nor_a_build_is_said() {
    let read = of_text(
        "compose.yaml",
        "services:\n  web:\n    image: example.com/web:1\n    ports: [\"8080:8080\"]\n  idle:\n    environment: {A: b}\n",
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(
        codes(&read),
        [("stack.unsupported", "services.idle", Level::Warning)]
    );
    assert!(
        read.findings[0]
            .fix
            .contains("neither an `image` nor a `build`")
    );
}

/// `port_values: null` is none (what MCP clients send for a property
/// they leave out), and the count, the names and the values are checked here, the validator
/// checking no `maxProperties`. A refusal names the rule, never a value or a name.
#[test]
fn port_values_are_null_or_within_their_rule() {
    let parse = |v: serde_json::Value| {
        serde_json::from_value::<DetectInput>(
            json!({ "repository": "fake:acme/shop", "port_values": v }),
        )
    };
    assert_eq!(
        parse(json!(null)).unwrap().port_values,
        PortValues::default()
    );
    let many: serde_json::Map<String, serde_json::Value> =
        (0..33).map(|i| (format!("V{i}"), json!("1"))).collect();
    for bad in [
        serde_json::Value::Object(many),
        json!({ "WEB_PORT": 9123 }),
        json!({ "1BAD": "port-value-0x72" }),
        json!({ "WEB_PORT": "9".repeat(256) }),
        json!(["port-value-0x73"]),
        json!("port-value-0x74"),
    ] {
        let said = parse(bad.clone()).unwrap_err().to_string();
        assert!(
            said.contains("`port_values` are at most 32"),
            "{bad}: {said}"
        );
        for value in ["0x72", "0x73", "0x74", "1BAD", "9123", "999"] {
            assert!(!said.contains(value), "{value} in {said}");
        }
    }
    let at_most: serde_json::Map<String, serde_json::Value> = (0..32)
        .map(|i| (format!("V{i}"), json!("9".repeat(255))))
        .collect();
    assert!(parse(serde_json::Value::Object(at_most)).is_ok());
}

/// What the detection read in all counts what ran out, what was skipped and a
/// cut listing from either read, beside the files, bytes and time of both.
#[test]
fn what_was_read_in_all_counts_both_reads() {
    let detector = ReadStats {
        files: 3,
        bytes: 100,
        ms: 5,
        truncated: true,
        skipped: vec!["big.json".into()],
        spent: None,
    };
    let stack = ReadStats {
        files: 1,
        bytes: 10,
        ms: 2,
        truncated: false,
        skipped: vec!["big.json".into(), ".env".into()],
        spent: Some(ever_one_build_detect::Spent::Files),
    };
    let all = read_in_all(&detector, &stack);
    assert_eq!((all.files, all.bytes, all.ms), (4, 110, 7));
    assert!(all.truncated);
    assert_eq!(all.skipped, ["big.json", ".env"]);
    assert_eq!(all.spent, Some(ever_one_build_detect::Spent::Files));
}

/// With no port asked, a stack none of whose services publishes
/// reaches the only service with a port (one an entry's variables gave no published port, or one
/// it listens on), and with several says them, asking for the variables' values when an entry's
/// gave no port; and a container range counts each of its ports.
#[test]
fn without_a_port_the_only_service_with_one_is_reached() {
    let at = |text: &str, port: Option<u16>| {
        of_text(
            "compose.yaml",
            text,
            &PortValues::default(),
            None,
            None,
            port,
        )
    };
    let unset = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:8080\"]\n  db:\n    image: example.com/db:1\n";
    let read = at(unset, None);
    assert_eq!(read.primary.as_deref(), Some("web"));
    assert_eq!(
        codes(&read),
        [(
            "stack.port_unresolved",
            "services.web.ports.0",
            Level::Warning
        )]
    );

    let two = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"${WEB_PORT}:8080\"]\n  admin:\n    image: example.com/admin:1\n    ports: [\"9000\"]\n";
    let read = at(two, None);
    assert_eq!(read.primary, None);
    let none = read
        .findings
        .iter()
        .find(|f| f.code == "stack.no_primary")
        .unwrap();
    assert_eq!(none.level, Level::Warning);
    assert_eq!(none.next.map(Next::as_str), Some("set_port_values"));
    assert!(
        none.fix.contains("web, admin") && none.fix.contains("`port_values`"),
        "{}",
        none.fix
    );
    let listening = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"8080\"]\n  admin:\n    image: example.com/admin:1\n    ports: [\"9000\"]\n";
    let read = at(listening, None);
    assert_eq!(read.primary, None);
    assert_eq!(
        codes(&read),
        [("stack.no_primary", "stack", Level::Warning)]
    );
    assert_eq!(read.findings[0].next, None);

    let range = "services:\n  web:\n    image: example.com/web:1\n    ports: [\"3000-3005\"]\n  admin:\n    image: example.com/admin:1\n    ports: [\"9000:9000\"]\n";
    let read = at(range, Some(3003));
    assert_eq!(read.primary.as_deref(), Some("web"));
    assert_eq!(codes(&read), []);
    let outside = at(range, Some(3006));
    assert_eq!(outside.primary, None);
    assert_eq!(
        codes(&outside),
        [("stack.port_not_published", "port 3006", Level::Blocker)]
    );
}

/// One budget for every value the services keep. A file within the
/// reader's bounds (256 KiB, its aliases adding at most ten times what it writes) fills every list
/// of 64 services through aliases, up to the reader's alias limit: 64 ports, 16 mounts and 16
/// `env_file`s of 1 KiB paths (in the repository), 32 `environment` names of 64
/// bytes and 64 dependencies each, over
/// 2 MiB of values. The values kept stay within [`KEPT_BYTES_MAX`] (256 KiB), in the file's
/// order, and one finding says how many were not; the detection document stays under 320 KiB (the
/// budget, the services' names and keys, and at most 48 KiB of findings). What
/// the budget drops is recorded, the last service's image, build and mounts, so a record taken
/// before the budget would miss them.
#[test]
fn a_stack_file_filled_to_the_alias_limit_keeps_at_most_its_budget() {
    let text = filled(FILLER);
    assert!(text.len() <= 256 * 1024, "{} bytes", text.len());
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(read.services.len(), SERVICES_MAX, "{:?}", read.findings);
    // The first service keeps every list whole, the last none.
    let first = &read.services[0];
    assert_eq!(
        (
            first.ports.len(),
            first.volumes.len(),
            first.env_files.len(),
            first.environment.len(),
            first.depends_on.len()
        ),
        (64, 16, 16, 32, 64)
    );
    let last = &read.services[SERVICES_MAX - 1];
    assert!(
        last.image.is_none()
            && last.build.is_none()
            && last.ports.is_empty()
            && last.volumes.is_empty()
            && last.env_files.is_empty()
            && last.environment.is_empty()
            && last.depends_on.is_empty(),
        "{last:?}"
    );
    assert!(first.image.is_some() && first.build.is_some(), "{first:?}");
    // The budget's drops are recorded at the last service.
    let s63: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.subject.starts_with("services.s63.") && f.code.ends_with("_dropped"))
        .map(|f| f.code.as_str())
        .collect();
    assert_eq!(
        s63,
        [
            "stack.image_dropped",
            "stack.build_dropped",
            "stack.mount_dropped"
        ]
    );
    let spent = read
        .findings
        .iter()
        .find(|f| f.subject == "stack" && f.fix.contains("256 KiB"))
        .expect("the budget is said");
    // A record: never cut, and a deploy's plan blocks on it.
    assert_eq!(spent.code, "stack.values_dropped");
    // Each service's name and keys, its lists empty, are under 200 bytes.
    let services = serde_json::to_vec(&read.services).unwrap().len();
    assert!(
        services <= KEPT_BYTES_MAX + SERVICES_MAX * 200,
        "{services} bytes"
    );
    let wire = wire(&read);
    assert!(wire.len() < 320 * 1024, "{} bytes", wire.len());
    // The file is at the reader's alias limit: with less text of its own, its aliases add more
    // than ten times what it writes, and it is refused.
    let refused = of_text(
        "compose.yaml",
        &filled(FILLER - 40_000),
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert!(refused.services.is_empty(), "{:?}", refused.services.len());
    assert_eq!(
        codes(&refused),
        [("stack.unsupported", "compose.yaml", Level::Warning)]
    );
    assert!(
        refused.findings[0].fix.contains("alias"),
        "{}",
        refused.findings[0].fix
    );
}

/// The primary is chosen before the budget, which counts its ports
/// first. In [`filled`]'s file, past the budget, the last service alone publishes the port asked
/// for: it is the primary and keeps its port, and no blocker says that no service publishes it,
/// though the services before it spend the budget and the one before it keeps no port.
#[test]
fn a_late_primary_keeps_its_ports_past_the_budget() {
    let mut text = filled(FILLER);
    text.push_str("    ports: [\"8080:8080\"]\n");
    assert!(text.len() <= 256 * 1024, "{} bytes", text.len());
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        Some(8080),
    );
    let said = codes(&read);
    assert_eq!(read.primary.as_deref(), Some("s63"), "{said:?}");
    assert_eq!(ports(&read, "s63"), [(Some(8080), 8080)]);
    assert!(
        !said
            .iter()
            .any(|(code, _, _)| *code == "stack.port_not_published"),
        "{said:?}"
    );
    assert!(
        read.findings
            .iter()
            .any(|f| f.subject == "stack" && f.fix.contains("256 KiB")),
        "{said:?}"
    );
    assert_eq!(
        ports(&read, "s62"),
        Vec::<(std::option::Option<u16>, u16)>::new()
    );
    assert!(wire(&read).len() < 320 * 1024);
}

/// A text whose grammar is ASCII keeps printable ASCII only. An
/// image reference and a name its `environment` sets that hold a letter outside ASCII are not
/// kept, each said at its key without the value; a mount whose target holds one is kept, a path's
/// grammar not being ASCII (a bind mount's source is a path in the repository);
/// the other service's image and the other name are kept. `web`, left with
/// nothing to run, has its image recorded, is said, and is not the primary.
#[test]
fn a_text_whose_grammar_is_ascii_is_kept_in_ascii_only() {
    let text = "services:\n  web:\n    image: example.com/w\u{e9}b:1\n    ports: [\"8080:8080\"]\n    environment: [CAF\u{c9}=1, OK=2]\n    volumes: [\"data:/var/lib/\u{e9}t\u{e9}\"]\n  db:\n    image: example.com/db:1\n";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let service = |name: &str| read.services.iter().find(|s| s.name == name).unwrap();
    let web = service("web");
    assert_eq!(web.image, None);
    assert_eq!(web.environment, ["OK"]);
    assert_eq!(web.volumes.len(), 1, "{:?}", web.volumes);
    assert_eq!(service("db").image.as_deref(), Some("example.com/db:1"));
    assert_eq!(
        codes(&read),
        [
            ("stack.no_primary", "stack", Level::Warning),
            ("stack.unsupported", "services.web.image", Level::Warning),
            (
                "stack.unsupported",
                "services.web.environment",
                Level::Warning
            ),
            ("stack.unsupported", "services.web", Level::Warning),
            ("stack.image_dropped", "services.web.image", Level::Warning),
        ]
    );
    for f in &read.findings[1..3] {
        assert!(f.fix.contains("outside printable ASCII"), "{}", f.fix);
    }
    assert_eq!(read.primary, None);
    let wire = wire(&read);
    for value in ["w\u{e9}b", "CAF\u{c9}"] {
        assert!(!wire.contains(value), "{value} in {wire}");
    }
}

/// A service's image the detection does not keep is recorded at its
/// `image` (`stack.image_dropped`), whatever left it out: a variable's default that is not a
/// reference (`web` and `built`, a user and a token, keeps one that is) or a text
/// past its bound (`long`); the budget's drops are recorded
/// too (`a_stack_file_filled_to_the_alias_limit_keeps_at_most_its_budget`). A service left with
/// neither an image nor a build is said once every drop is made, and is never the primary: `web`
/// alone publishes a port, yet no service is chosen, and the finding that says so names it. A
/// service built when its image is not kept (`built`) and one whose image is kept (`db`) run.
#[test]
fn an_image_the_detection_does_not_keep_is_recorded() {
    let text = format!(
        "services:
  web:
    image: \"${{REGISTRY:-deploy:tok-0x88@registry.example.com}}/web:1\"
    ports: [\"8080:80\"]
  long:
    image: example.com/{}:1
  built:
    image: \"${{REGISTRY:-deploy:tok-0x88@registry.example.com}}/built:1\"
    build: .
  db:
    image: example.com/db:1
",
        "a".repeat(1_100)
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(read.primary, None, "{:?}", codes(&read));
    let recorded: Vec<(&str, Level)> = read
        .findings
        .iter()
        .filter(|f| f.code == "stack.image_dropped")
        .map(|f| (f.subject.as_str(), f.level))
        .collect();
    assert_eq!(
        recorded,
        [
            ("services.web.image", Level::Warning),
            ("services.long.image", Level::Warning),
            ("services.built.image", Level::Warning),
        ]
    );
    let idle: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.code == "stack.unsupported" && f.fix.starts_with("The service has neither"))
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(idle, ["services.web", "services.long"]);
    let none = read
        .findings
        .iter()
        .find(|f| f.code == "stack.no_primary")
        .expect("no service is chosen");
    assert!(none.fix.ends_with("is not reached: web."), "{}", none.fix);
    let runs: Vec<&str> = read
        .services
        .iter()
        .filter(|s| s.image.is_some() || s.build.is_some())
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(runs, ["built", "db"]);
    // The defaults' token is nowhere on the wire.
    let wire = wire(&read);
    assert!(!wire.contains("tok-0x88"), "{wire}");
}

/// An image whose default is itself a reference is kept as written
/// (read both ways: the variable as a letter, the default in its place), with the build beside it,
/// so a deploy's plan does not block on the usual `${REGISTRY:-…}` idiom. A default that is not a
/// reference (a user and a token) and a `:?` modifier still drop the image, each with its record.
#[test]
fn an_image_whose_default_is_a_reference_is_kept() {
    let text = "services:
  web:
    image: \"${REGISTRY:-registry.example.com/acme}/web:1\"
    build: .
  token:
    image: \"${X:-deploy:tok-0x89@registry.example.com/app}\"
  required:
    image: \"${X:?err}\"
";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let kept: Vec<(&str, Option<&str>, bool)> = read
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.image.as_deref(), s.build.is_some()))
        .collect();
    assert_eq!(
        kept,
        [
            (
                "web",
                Some("${REGISTRY:-registry.example.com/acme}/web:1"),
                true
            ),
            ("token", None, false),
            ("required", None, false),
        ]
    );
    let recorded: Vec<&str> = read
        .findings
        .iter()
        .filter(|f| f.code == "stack.image_dropped")
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(
        recorded,
        ["services.token.image", "services.required.image"]
    );
    assert!(!wire(&read).contains("tok-0x89"));
}

/// A service that does not run and publishes a port is named even
/// when a primary is chosen with nothing else said, so the address never moves to another service
/// unsaid. `web` cannot run (its image's default is not a reference), `api` runs and is the
/// primary, and a warning names both. With `web` running, both publish, none is chosen (a
/// blocker), and no service is said not to be reached.
#[test]
fn a_service_that_does_not_run_is_said_beside_the_primary() {
    let text = |web: &str| {
        format!(
            "services:\n  web:\n    image: \"{web}\"\n    ports: [\"8080:80\"]\n  api:\n    image: example.com/api:1\n    ports: [\"3000:3000\"]\n"
        )
    };
    let detect = |text: &str| {
        of_text(
            "compose.yaml",
            text,
            &PortValues::default(),
            None,
            None,
            None,
        )
    };
    let idle = detect(&text(
        "${REGISTRY:-deploy:tok-0x8b@registry.example.com}/web:1",
    ));
    assert_eq!(idle.primary.as_deref(), Some("api"), "{:?}", codes(&idle));
    let said: Vec<&Finding> = idle
        .findings
        .iter()
        .filter(|f| f.fix.contains("is not reached"))
        .collect();
    assert_eq!(said.len(), 1, "{:?}", idle.findings);
    assert_eq!(
        (
            said[0].code.as_str(),
            said[0].subject.as_str(),
            said[0].level
        ),
        ("stack.unsupported", "stack", Level::Warning)
    );
    assert!(
        said[0].fix.starts_with("The stack is reached at api,")
            && said[0].fix.ends_with("is not reached: web."),
        "{}",
        said[0].fix
    );
    // The default's token is nowhere on the wire.
    let idle_wire = wire(&idle);
    assert!(!idle_wire.contains("tok-0x8b"), "{idle_wire}");
    let both = detect(&text("example.com/web:1"));
    assert_eq!(both.primary, None);
    assert!(
        both.findings
            .iter()
            .any(|f| f.code == "stack.no_primary" && f.level == Level::Blocker),
        "{:?}",
        codes(&both)
    );
    assert!(
        !both
            .findings
            .iter()
            .any(|f| f.fix.contains("is not reached")),
        "{:?}",
        both.findings
    );
}

/// An empty `include`, `volumes_from` or `extends` declares
/// nothing, and Compose reads the file as if the key were absent: no record.
#[test]
fn an_empty_declaration_is_not_recorded() {
    for text in [
        "include: []\nservices:\n  web:\n    image: example.com/web:1\n",
        "services:\n  web:\n    image: example.com/web:1\n    volumes_from: []\n",
        "services:\n  web:\n    image: example.com/web:1\n    extends: {}\n",
    ] {
        let read = of_text(
            "compose.yaml",
            text,
            &PortValues::default(),
            None,
            None,
            None,
        );
        let recorded: Vec<(&str, &str, Level)> = codes(&read)
            .into_iter()
            .filter(|(code, _, _)| RECORD_CODES.contains(code))
            .collect();
        assert!(recorded.is_empty(), "{text}: {recorded:?}");
    }
}

/// What a service declares outside its `volumes`, and the files a
/// stack file includes, are recorded and never cut: its `tmpfs` mounts at its `tmpfs`
/// (`stack.tmpfs_dropped`, how many), its `volumes_from` and its `extends` at the service
/// (`stack.volumes_from_dropped`, `stack.extends_dropped`), and `include` at `include`
/// (`stack.include_dropped`). With more findings ahead than the cap lists, the reader's own word
/// on `include` (the file's, said last) is cut and the records stay. A service with none of them
/// (`db`) has no record, nor a file with no `include`.
#[test]
fn what_a_stack_declares_elsewhere_is_recorded() {
    let keys: Vec<String> = (0..100).map(|i| format!("    k{i}: 1\n")).collect();
    let text = format!(
        "include: [ops.yaml]
services:
  app:
    image: example.com/app:1
    read_only: true
    tmpfs: [/tmp, /run]
    volumes_from: [db]
    extends: {{service: base}}
  db:
    image: example.com/db:1
{}",
        keys.concat()
    );
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let recorded: Vec<(&str, &str, Level)> = codes(&read)
        .into_iter()
        .filter(|(code, _, _)| RECORD_CODES.contains(code))
        .collect();
    assert_eq!(
        recorded,
        [
            ("stack.include_dropped", "include", Level::Warning),
            ("stack.tmpfs_dropped", "services.app.tmpfs", Level::Warning),
            ("stack.volumes_from_dropped", "services.app", Level::Warning),
            ("stack.extends_dropped", "services.app", Level::Warning),
        ]
    );
    let tmpfs = read
        .findings
        .iter()
        .find(|f| f.code == "stack.tmpfs_dropped")
        .map_or_default(|f| f.fix.as_str());
    assert!(
        tmpfs.starts_with("2 of the 2 `tmpfs` mounts the service declares are not kept"),
        "{tmpfs}"
    );
    // The cap is reached, and the reader's own `include` finding, the last, is cut.
    assert!(
        read.findings
            .iter()
            .any(|f| f.subject == "stack" && f.fix.contains("more findings")),
        "{:?}",
        codes(&read)
    );
    assert!(
        !read
            .findings
            .iter()
            .any(|f| f.code == "stack.unsupported" && f.subject == "include"),
        "{:?}",
        codes(&read)
    );
    let plain = of_text(
        "compose.yaml",
        "services:\n  db:\n    image: example.com/db:1\n    ports: [\"5432:5432\"]\n    volumes: [\"data:/data\"]\n",
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(codes(&plain), []);
}

/// The records come on top of the findings' cap, so their worst
/// case is reserved inside the bound and taken off the values' budget up front. One file fills it
/// all at once ([`everywhere`]): the values' budget spent, the findings' cap reached (64, then one
/// that says how many more), and every record: the six a service can have for each of 64 services
/// with 64-byte names, and the file's three (its services, `include` and the
/// values the budget drops). The detection document stays within 320 KiB.
#[test]
fn a_stack_file_filling_every_bound_at_once_says_at_most_320_kib() {
    let text = everywhere();
    assert!(text.len() <= 256 * 1024, "{} bytes", text.len());
    let read = of_text(
        "compose.yaml",
        &text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    assert_eq!(read.services.len(), SERVICES_MAX, "{:?}", codes(&read));
    let (records, listed): (Vec<&Finding>, Vec<&Finding>) = read
        .findings
        .iter()
        .partition(|f| RECORD_CODES.contains(&f.code.as_str()));
    assert_eq!(records.len(), 6 * SERVICES_MAX + 3, "{records:?}");
    for code in RECORD_CODES {
        assert!(records.iter().any(|f| f.code == code), "{code}");
    }
    assert_eq!(listed.len(), FINDINGS_MAX + 1, "{listed:?}");
    assert!(
        listed[FINDINGS_MAX].fix.contains("more findings"),
        "{}",
        listed[FINDINGS_MAX].fix
    );
    assert!(
        read.findings
            .iter()
            .any(|f| f.subject == "stack" && f.fix.starts_with("The services' values reach")),
        "the budget is spent: {:?}",
        codes(&read)
    );
    let wire = wire(&read);
    assert!(wire.len() <= 320 * 1024, "{} bytes", wire.len());
    // What another file could write past this one, each part at its bound: the findings at their
    // bytes cap (counted as [`super::capped`] counts them), the records at the reserve, the values
    // at the budget, an `image` and a `build` key at each service, a primary's name and the
    // largest count in the one that says how many more. The document still fits.
    let json = |f: &Finding| serde_json::to_vec(f).unwrap().len();
    let findings_room = super::FINDINGS_BYTES_MAX
        .saturating_sub(listed[..FINDINGS_MAX].iter().map(|f| json(f)).sum());
    let records_room =
        super::records_reserve().saturating_sub(records.iter().map(|f| json(f) + 1).sum());
    let values: usize = read.services.iter().map(values_written).sum();
    let values_room = super::values_budget().saturating_sub(values);
    let keys_room: usize = read
        .services
        .iter()
        .map(|s| {
            usize::from(s.image.is_none()) * ",\"image\":".len()
                + usize::from(s.build.is_none()) * ",\"build\":".len()
        })
        .sum();
    let primary_room =
        (super::NAME_MAX + 2).saturating_sub(serde_json::to_vec(&read.primary).unwrap().len());
    let count_room = usize::MAX.to_string().len();
    let projected = wire.len()
        + findings_room
        + records_room
        + values_room
        + keys_room
        + primary_room
        + count_room;
    assert!(
        projected <= 320 * 1024,
        "{projected} bytes: {} written, {findings_room} findings, {records_room} records, \
         {values_room} values, {keys_room} keys, {primary_room} primary",
        wire.len()
    );
}

/// The bytes `service`'s values take as [`super::budgeted`] counts them: each image, build,
/// port, exposed port, probe, port variable, mount, dependency, `environment` name, `env_file`,
/// replicas, limit, restart policy and key not carried, its JSON and a comma, and the key of a
/// probe, replicas, limit or restart policy (written only with its value).
fn values_written(service: &ever_one_formats::compose::StackService) -> usize {
    fn each<T: serde::Serialize>(items: &[T]) -> usize {
        items.iter().map(super::written).sum()
    }
    fn keyed<T: serde::Serialize>(key: &str, value: Option<&T>) -> usize {
        value.map_or(0, |v| super::written(v) + key.len() + 3)
    }
    each(service.image.as_slice())
        + each(service.build.as_slice())
        + each(&service.ports)
        + each(&service.expose)
        + keyed("probe", service.probe.as_ref())
        + each(&service.port_variables)
        + each(&service.volumes)
        + each(&service.depends_on)
        + each(&service.environment)
        + each(&service.env_files)
        + keyed("replicas", service.replicas.as_ref())
        + keyed("cpu_millis", service.cpu_millis.as_ref())
        + keyed("memory_mib", service.memory_mib.as_ref())
        + keyed("restart", service.restart.as_ref())
        + each(&service.not_carried)
}

/// The reserve is the records' worst case. The codes it counts are
/// the ones the cap never cuts, what [`everywhere`] records (every record, for 64 services) fits
/// in it, and the values get the rest of [`KEPT_BYTES_MAX`], at least half of it.
#[test]
fn the_records_reserve_holds_every_record_at_its_largest() {
    assert_eq!(super::RECORDS.as_slice(), RECORD_CODES.as_slice());
    let reserve = super::records_reserve();
    assert_eq!(super::values_budget() + reserve, KEPT_BYTES_MAX);
    assert!(
        super::values_budget() >= KEPT_BYTES_MAX / 2,
        "{reserve} bytes reserved"
    );
    let read = of_text(
        "compose.yaml",
        &everywhere(),
        &PortValues::default(),
        None,
        None,
        None,
    );
    let recorded: usize = read
        .findings
        .iter()
        .filter(|f| RECORD_CODES.contains(&f.code.as_str()))
        .map(|f| serde_json::to_vec(f).unwrap().len() + 1)
        .sum();
    assert!(recorded <= reserve, "{recorded} of {reserve} bytes");
}

/// [`everywhere`]'s text of its own, in one scalar no service reads, so its aliases stay within
/// the reader's bound (ten times what the file writes).
const EVERYWHERE_FILL: usize = 80_000;

/// A stack file that fills every bound of the detection at once:
/// 64 services with 64-byte names, each merging one anchored mapping whose image (a `:?`
/// modifier), build (not in the repository), unread mount, `tmpfs`, `volumes_from` and `extends`
/// give it every record a service can have, and whose 64 published ports and eight mounts of a
/// 1 KiB path spend the values' budget (its own record); one more service past the
/// 64 and an `include` give the file's other two records; the services' findings pass the cap.
fn everywhere() -> String {
    let path = format!("p/{}", "p".repeat(999));
    let ports: Vec<String> = (0..64).map(|i| format!("\"{}:80\"", 10_000 + i)).collect();
    let paths = ["*p"; 8].join(", ");
    let mut text = format!(
        "include: [ops.yaml]\nx-fill: \"{}\"\nx-path: &p \"{path}\"\nx-service: &service\n  image: \"${{R:?example.com/s}}:1\"\n  build: /srv/b\n  ports: [{}]\n  volumes: [{paths}, {{type: bind}}]\n  tmpfs: [/run]\n  volumes_from: [other]\n  extends: {{service: base}}\nservices:\n",
        "f".repeat(EVERYWHERE_FILL),
        ports.join(", "),
    );
    for i in 0..SERVICES_MAX {
        let name = format!("s{i:02}{}", "n".repeat(61));
        text.push_str("  ");
        text.push_str(&name);
        text.push_str(":\n    <<: *service\n");
    }
    text.push_str("  past:\n    image: example.com/past:1\n");
    text
}

/// The bytes of text [`filled`]'s file writes of its own, in one scalar no service reads.
const FILLER: usize = 230_000;

/// A stack file of 64 services, each merging one anchored mapping (an image, a build from the
/// file's directory) whose lists alias one 1 KiB path, with `fill` bytes of text of its own.
fn filled(fill: usize) -> String {
    // A path in the repository, so an `env_file` keeps it.
    let path = format!("p/{}", "p".repeat(999));
    let ports: Vec<String> = (0..64).map(|i| format!("\"{}:80\"", 10_000 + i)).collect();
    let paths = vec!["*p"; 16].join(", ");
    let names: Vec<String> = (0..32)
        .map(|i| format!("E{i:02}{}", "N".repeat(61)))
        .collect();
    let services: Vec<String> = (0..64).map(|i| format!("s{i}")).collect();
    let mut text = format!(
        "x-fill: \"{}\"\nx-path: &p \"{path}\"\nx-service: &service\n  image: example.com/s:1\n  build: .\n  ports: [{}]\n  volumes: [{paths}]\n  env_file: [{paths}]\n  environment: [{}]\n  depends_on: [{}]\nservices:\n",
        "f".repeat(fill),
        ports.join(", "),
        names.join(", "),
        services.join(", "),
    );
    for name in &services {
        text.push_str("  ");
        text.push_str(name);
        text.push_str(":\n    <<: *service\n");
    }
    text
}

/// What a service runs with reaches the detection's document through
/// the detection's own passes, as the formats crate carries it: a dependency with its condition,
/// the `expose` ports, the replicas, and the keys the stack does not carry by name (a command,
/// `secrets`, the mounts of a volume the file configures as `external`). Never a value of the
/// file: neither a command's words nor a secret's name.
#[test]
fn what_a_service_runs_with_reaches_the_document_by_name() {
    let text = "services:\n  web:\n    image: example.com/web:1\n    command: [serve, cmd-literal-0xa1]\n    expose: [9000]\n    deploy: {replicas: 2}\n    depends_on: {db: {condition: service_healthy}}\n  db:\n    image: example.com/db:1\n    secrets: [secret-name-0xa2]\n    volumes: [\"data:/var/lib/data\"]\nvolumes:\n  data: {external: true}\n";
    let read = of_text(
        "compose.yaml",
        text,
        &PortValues::default(),
        None,
        None,
        None,
    );
    let written = wire(&read);
    let doc: serde_json::Value = serde_json::from_str(&written).unwrap();
    let services = &doc["services"];
    assert_eq!(
        services[0]["depends_on"],
        json!([{ "service": "db", "condition": "healthy" }]),
        "{written}"
    );
    assert_eq!(services[0]["expose"], json!([9000]), "{written}");
    assert_eq!(services[0]["replicas"], 2, "{written}");
    assert_eq!(services[0]["not_carried"], json!(["command"]), "{written}");
    assert_eq!(
        services[1]["not_carried"],
        json!(["secrets", "volumes"]),
        "{written}"
    );
    for literal in ["cmd-literal-0xa1", "secret-name-0xa2"] {
        assert!(!written.contains(literal), "{literal}: {written}");
    }
}
