//! H62 (spec 083 plan §4): a stack's ports read after interpolation, in Compose's order (the
//! person's values, then `.env`, then the file's inline default, then the sample file last, for the
//! variables a `ports` entry names only), each variable noted with its source; aliases capped; what
//! is left unresolved said, never guessed, and never read as a port.

use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{
    Compose, Interpolated, PortMapping, Setter, Source, Variables, read_yaml, read_yaml_with,
};
use crate::{FindingKind, ReadError};

/// One file of `compose-stack`, a copy of the deploy flow's fixture of that name (H62's corpus,
/// plan §11) kept in this crate, so that its tests read no plugin's folder.
fn compose_stack(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/compose-stack")
        .join(file);
    std::fs::read_to_string(path).unwrap()
}

fn vars(given: &[(&str, &str)], dotenv: Option<&str>, sample: Option<&str>) -> Variables {
    Variables {
        given: given
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        dotenv: dotenv.map(str::to_owned),
        sample: sample.map(str::to_owned),
    }
}

fn web(read: &Compose) -> Vec<PortMapping> {
    read.services
        .iter()
        .find(|s| s.name == "web")
        .unwrap()
        .ports
        .clone()
}

/// `web`'s published ports, and the source of each variable its entries named.
fn read_ports(text: &str, variables: &Variables) -> (Vec<Option<u16>>, Vec<(String, Source)>) {
    let read = read_yaml_with(text, variables).unwrap();
    (
        web(&read).iter().map(|p| p.published).collect(),
        read.interpolated
            .iter()
            .map(|i| (i.variable.clone(), i.source))
            .collect(),
    )
}

fn from(variable: &str, source: Source) -> Vec<(String, Source)> {
    vec![(variable.to_owned(), source)]
}

fn mapping(target: u16, published: Option<u16>, protocol: &str) -> PortMapping {
    PortMapping {
        target,
        published,
        published_last: None,
        target_last: None,
        host_ip: None,
        protocol: protocol.into(),
    }
}

/// The finding at `services.web.ports.<i>`.
fn finding_at(read: &Compose, i: usize) -> String {
    let at = format!("services.web.ports.{i}");
    let finding = read
        .findings
        .iter()
        .find(|f| f.path == at)
        .unwrap_or_else(|| panic!("none at {at}: {:?}", read.findings));
    assert_eq!(finding.kind, FindingKind::Unsupported);
    finding.message.clone()
}

/// The acceptance: `compose-stack`'s `"${WEB_PORT:-8080}:8080"` is read after interpolation, with
/// its sample file beside it: published on 8080, the file's default (the sample is read only for
/// what nothing else gave), and on the person's value when they give one; never as a host
/// address `${WEB_PORT`. Each variable is noted with its source; nothing is left as a finding.
#[test]
fn the_stacks_ports_are_read_after_interpolation() {
    let text = compose_stack("compose.yaml");
    let sample = compose_stack(".env.example");
    let read = read_yaml_with(&text, &vars(&[], None, Some(&sample))).unwrap();
    assert_eq!(
        web(&read),
        vec![PortMapping {
            target: 8080,
            published: Some(8080),
            published_last: None,
            target_last: None,
            host_ip: None,
            protocol: "tcp".into(),
        }]
    );
    assert_eq!(
        read.interpolated,
        vec![Interpolated {
            path: "services.web.ports.0".into(),
            variable: "WEB_PORT".into(),
            source: Source::Default,
        }]
    );
    assert!(
        read.findings
            .iter()
            .all(|f| !f.path.starts_with("services.web.ports")),
        "{:?}",
        read.findings
    );
    assert_eq!(
        read_ports(&text, &vars(&[("WEB_PORT", "9000")], None, Some(&sample))),
        (vec![Some(9000)], from("WEB_PORT", Source::Given))
    );
}

/// Compose's order: the person's values, then `.env`, then the file's inline default, then the
/// sample file last, only for a variable nothing else gave (a guess, and noted as one).
#[test]
fn given_then_dotenv_then_the_inline_default_then_the_sample() {
    let with_default =
        "services:\n  web:\n    image: x\n    ports:\n      - \"${WEB_PORT:-8080}:80\"\n";
    let without = "services:\n  web:\n    image: x\n    ports:\n      - \"${WEB_PORT}:80\"\n";
    let dotenv = Some("WEB_PORT=7000\n");
    let sample = Some("WEB_PORT=6000\n");
    let given = [("WEB_PORT", "9000")];
    assert_eq!(
        read_ports(with_default, &vars(&given, dotenv, sample)),
        (vec![Some(9000)], from("WEB_PORT", Source::Given))
    );
    // `.env` before the file's default, as `docker compose up` reads the same repository.
    assert_eq!(
        read_ports(with_default, &vars(&[], dotenv, sample)),
        (vec![Some(7000)], from("WEB_PORT", Source::Dotenv))
    );
    // The default before the sample.
    assert_eq!(
        read_ports(with_default, &vars(&[], None, sample)),
        (vec![Some(8080)], from("WEB_PORT", Source::Default))
    );
    // The sample only fills what nothing else did.
    assert_eq!(
        read_ports(without, &vars(&[], None, sample)),
        (vec![Some(6000)], from("WEB_PORT", Source::Sample))
    );
    assert_eq!(
        read_ports(without, &vars(&[], dotenv, sample)),
        (vec![Some(7000)], from("WEB_PORT", Source::Dotenv))
    );
    assert_eq!(
        read_ports(without, &vars(&given, dotenv, sample)),
        (vec![Some(9000)], from("WEB_PORT", Source::Given))
    );
    // `:-` takes the default for an empty value too; `-` only for an unset one.
    let empty = [("WEB_PORT", "")];
    assert_eq!(
        read_ports(with_default, &vars(&empty, dotenv, None)),
        (vec![Some(8080)], from("WEB_PORT", Source::Default))
    );
    let dash = "services:\n  web:\n    image: x\n    ports:\n      - \"${WEB_PORT-8080}:80\"\n";
    // `-` keeps the empty value: `:80`, published on no port read here (the container port is
    // kept, unpublished).
    assert_eq!(read_ports(dash, &vars(&empty, None, None)).0, vec![None]);
    assert_eq!(
        read_ports(dash, &vars(&[], None, None)),
        (vec![Some(8080)], from("WEB_PORT", Source::Default))
    );
    // The long form, and the bare `$VAR`, the same.
    let long = "services:\n  web:\n    image: x\n    ports:\n      - target: 80\n        published: \"${WEB_PORT:-8081}\"\n";
    assert_eq!(
        read_ports(long, &vars(&[], None, sample)),
        (vec![Some(8081)], from("WEB_PORT", Source::Default))
    );
    let bare = "services:\n  web:\n    image: x\n    ports:\n      - \"$WEB_PORT:80\"\n";
    assert_eq!(
        read_ports(bare, &vars(&[], None, sample)),
        (vec![Some(6000)], from("WEB_PORT", Source::Sample))
    );
}

/// The control: `.env` is read for a port's variables only, and only the number is kept. A secret
/// beside it in `.env` is read into nothing, nor is the variable used for the port kept as text;
/// the environment's `${POSTGRES_PASSWORD}` stays as written; the values' debug form names none.
#[test]
fn the_dotenv_value_is_kept_only_as_the_port_number() {
    let text = compose_stack("compose.yaml");
    let variables = vars(
        &[],
        Some("WEB_PORT=7311\nPOSTGRES_PASSWORD=s3cret-in-dotenv\n"),
        Some(&compose_stack(".env.example")),
    );
    let read = read_yaml_with(&text, &variables).unwrap();
    assert_eq!(web(&read)[0].published, Some(7311));
    let json = serde_json::to_string(&read).unwrap();
    assert!(!json.contains("s3cret-in-dotenv"), "{json}");
    assert!(
        !json.contains("\"7311\""),
        "the port is kept as a number only: {json}"
    );
    assert_eq!(json.matches("7311").count(), 1, "{json}");
    assert!(json.contains("${POSTGRES_PASSWORD}"), "{json}");
    assert!(json.contains("\"source\":\"dotenv\""), "{json}");
    let debug = format!("{variables:?} {read:?}");
    assert!(!debug.contains("s3cret-in-dotenv"), "{debug}");
}

/// What has no value is said, never a wrong port: a variable with no value anywhere, a required one
/// (`:?`) with its message, a value that is no port, a variable in a default. Nothing is published
/// from such an entry; the container port the file writes is kept, unpublished, and one with a
/// variable is not.
#[test]
fn a_port_left_unresolved_is_a_finding_never_a_wrong_port() {
    let cases = [
        ("\"${NOPE}:80\"", "`NOPE` has no value", Some(80)),
        (
            "\"${NEED:?set NEED to the public port}:80\"",
            "set NEED to the public port",
            Some(80),
        ),
        ("\"${WORD}:80\"", "not a port", Some(80)),
        ("\"127.0.0.1:${WORD}:80\"", "not a port", Some(80)),
        (
            "\"${OUTER:-${INNER}}:80\"",
            "a variable in a default",
            Some(80),
        ),
        ("\"8080:${NOPE}\"", "`NOPE` has no value", None),
        ("\"8080:${WORD}\"", "not a port", None),
    ];
    for (entry, said, kept) in cases {
        let text = format!(
            "services:\n  web:\n    image: x\n    ports:\n      - {entry}\n      - \"9090:90\"\n"
        );
        // An empty value in the sample file is no value.
        let read = read_yaml_with(
            &text,
            &vars(
                &[("WORD", "eighty")],
                Some("OTHER=1\n"),
                Some("NOPE=\nNEED=\n"),
            ),
        )
        .unwrap();
        let expected: Vec<PortMapping> = kept
            .map(|target| mapping(target, None, "tcp"))
            .into_iter()
            .chain([mapping(90, Some(9090), "tcp")])
            .collect();
        assert_eq!(web(&read), expected, "{entry}");
        let message = finding_at(&read, 0);
        assert!(message.contains(said), "{entry}: {message}");
        let kept_said = "only the container port the file writes (80) is kept, unpublished";
        assert_eq!(
            message.contains(kept_said),
            kept.is_some(),
            "{entry}: {message}"
        );
        assert!(!message.contains("eighty"), "{message}");
        assert!(read.interpolated.is_empty(), "{entry}");
    }
}

/// The reader without values (`read_yaml`, the apps import's) publishes nothing from an entry with
/// a variable: no host address `${WEB_PORT`, and a finding at the entry. The container port the
/// file writes is kept, unpublished, the short form and the long form alike. An entry beside it
/// with no variable still reads.
#[test]
fn read_yaml_keeps_only_the_container_port_the_file_writes() {
    let read = read_yaml(&compose_stack("compose.yaml")).unwrap();
    assert_eq!(web(&read), vec![mapping(8080, None, "tcp")]);
    let long = "services:\n  web:\n    image: x\n    ports:\n      - target: 80\n        published: \"${WEB_PORT:-8081}\"\n      - \"9090:90\"\n";
    let read_long = read_yaml(long).unwrap();
    assert_eq!(
        web(&read_long),
        vec![mapping(80, None, "tcp"), mapping(90, Some(9090), "tcp")]
    );
    for read in [read, read_long] {
        let at: Vec<&str> = read
            .findings
            .iter()
            .filter(|f| f.path.starts_with("services.web.ports"))
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(at, ["services.web.ports.0"], "{:?}", read.findings);
        assert!(finding_at(&read, 0).contains("is kept, unpublished"));
        assert_eq!(
            read.interpolated,
            [] as [crate::compose::interpolate::Interpolated; 0]
        );
    }
}

/// A container port the file writes is kept, unpublished, when a variable elsewhere in the entry is
/// left unresolved. It is what Compose runs: an unset variable is blank, and `:5432` publishes on a
/// port the host picks. The finding stays at the entry, and nothing is published, so nothing is
/// guessed: a host address taken from a variable never leaves a published port the file writes on
/// every interface. A container side (target or protocol) with a variable keeps no port.
#[test]
fn a_container_port_the_file_writes_is_kept_unpublished() {
    let text = "services:\n  web:\n    image: x\n    ports:\n      - \"${DB_PORT}:5432\"\n      - \"127.0.0.1:${P}:53/udp\"\n      - target: 80\n        published: 8080\n        host_ip: \"${IP}\"\n      - target: 81\n        protocol: udp\n        published: \"${P}\"\n      - \"8080:${T}\"\n      - target: \"${T}\"\n        published: 8081\n      - \"8082:82/${PROTO}\"\n";
    for read in [
        read_yaml(text).unwrap(),
        read_yaml_with(text, &Variables::default()).unwrap(),
    ] {
        assert_eq!(
            web(&read),
            vec![
                mapping(5432, None, "tcp"),
                mapping(53, None, "udp"),
                mapping(80, None, "tcp"),
                mapping(81, None, "udp"),
            ]
        );
        for (i, target) in ["5432", "53", "80", "81"].into_iter().enumerate() {
            let message = finding_at(&read, i);
            let kept = format!("only the container port the file writes ({target}) is kept");
            assert!(message.contains(&kept), "{i}: {message}");
        }
        for i in 4..7 {
            let message = finding_at(&read, i);
            assert!(
                message.ends_with("no port is read from it"),
                "{i}: {message}"
            );
        }
        assert_eq!(
            read.interpolated,
            [] as [crate::compose::interpolate::Interpolated; 0]
        );
    }
}

/// The alias bound (plan §4): a file whose aliases add more nodes than ten times what it writes, or
/// 50,000 for a smaller file, is refused, quickly and before any is copied; one that adds exactly
/// 50,000 still reads, and so do ordinary anchors.
#[test]
fn aliases_that_expand_past_the_cap_are_refused() {
    // Ten aliases of the line before on each line: 10^9 nodes once copied.
    let lines = (1..9)
        .map(|i| {
            let prev = vec![format!("*a{}", i - 1); 10].join(", ");
            format!("a{i}: &a{i} [{prev}]\n")
        })
        .collect::<Vec<_>>()
        .concat();
    let bomb = format!(
        "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n{lines}services:\n  web:\n    image: x\n    labels: *a8\n"
    );
    let started = Instant::now();
    let refused = read_yaml(&bomb);
    assert!(
        started.elapsed() < Duration::from_mins(1),
        "{:?}",
        started.elapsed()
    );
    match refused {
        Err(ReadError::Syntax(why)) => assert!(why.contains("aliases"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
    // A list of 99 names is 100 nodes, and the file writes about 610 in all, so the floor bounds
    // it: 500 copies add 50,000 (read), 501 add 50,100 (refused).
    let names = vec!["n"; 99].join(", ");
    let copies = |n: usize| {
        format!(
            "x-names: &names [{names}]\nx-copies: [{}]\nservices:\n  web:\n    image: x\n",
            vec!["*names"; n].join(", ")
        )
    };
    assert!(
        read_yaml(&copies(500)).is_ok(),
        "{:?}",
        read_yaml(&copies(500))
    );
    assert!(
        matches!(
            read_yaml(&copies(501)),
            Err(ReadError::Syntax(why)) if why.contains("more than 50000 nodes")
        ),
        "{:?}",
        read_yaml(&copies(501))
    );
    // The count reads what the YAML reader reads: a file with a byte-order mark too.
    assert!(read_yaml("\u{feff}services:\n  web:\n    image: x\n").is_ok());
    // An alias inside its own anchor is refused too, by name and within a time bound: a reader that
    // built it would never end.
    assert_eq!(
        read_within_a_bound("x-loop: &loop [*loop]\nservices:\n  web:\n    image: x\n"),
        Err(ReadError::Syntax(
            "the file uses an alias inside the value its anchor names: an alias may only repeat \
             a value that ends before it"
                .to_owned()
        ))
    );
    let small = "x-base: &base\n  image: busybox\nservices:\n  web: *base\n";
    assert_eq!(
        read_yaml(small).unwrap().services[0].image.as_deref(),
        Some("busybox")
    );
}

/// The pass that counts aliases never recurses: a file nested 50,000 levels deep (100 KB) is
/// refused past 128 levels, the YAML reader's own limit, on a 2 MiB stack (a tokio worker's, where
/// an import runs), where a reader that recursed would overflow the stack and abort the process. A
/// file nested 100 levels still reads.
#[test]
fn deep_nesting_is_refused_without_recursing() {
    let deep = format!("# services\n{}x", "- ".repeat(50_000));
    let read = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || read_yaml(&deep).map(|_| ()))
        .unwrap()
        .join()
        .unwrap();
    match read {
        Err(ReadError::Syntax(why)) => assert!(why.contains("deeper than 128"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
    let within = format!(
        "x-deep:\n  {}x\nservices:\n  web:\n    image: x\n",
        "- ".repeat(100)
    );
    assert!(read_yaml(&within).is_ok(), "{:?}", read_yaml(&within));
}

/// `text` read on a 2 MiB stack (a tokio worker's): why it is refused, if it is.
fn read_on_a_small_stack(text: String) -> Result<(), ReadError> {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || read_yaml(&text).map(|_| ()))
        .unwrap()
        .join()
        .unwrap()
}

/// How long reading a few lines may take. It takes microseconds: this bounds a read that would
/// never end, it does not measure one.
const READ_BOUND: Duration = Duration::from_secs(2);

/// How often a wait of [`READ_BOUND`] looks. It ends after its last look, so a machine that stands
/// still takes one look from it, not all of them.
const LOOKS: u32 = 200;

/// [`read_yaml`] on a 2 MiB stack (a tokio worker's), within [`READ_BOUND`]. A read that does not
/// end in time cannot be stopped, and it holds more memory each moment, so the test process ends
/// there, rather than go on with the other tests beside it. The reason is written to the
/// process's own stderr: the test harness would print captured output only when the test
/// returns, which it never does.
fn read_within_a_bound(text: &str) -> Result<(), ReadError> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let owned = text.to_owned();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let _ = sender.send(read_yaml(&owned).map(|_| ()));
        })
        .unwrap();
    let mut answer = Err(std::sync::mpsc::RecvTimeoutError::Timeout);
    for _ in 0..LOOKS {
        answer = receiver.recv_timeout(READ_BOUND / LOOKS);
        if !matches!(answer, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            break;
        }
    }
    match answer {
        Ok(got) => got,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("read({text:?}) panicked"),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = writeln!(
                std::io::stderr(),
                "read({text:?}) did not end within {READ_BOUND:?}: it would never end"
            );
            std::process::exit(101)
        }
    }
}

/// A stack with `extra` at the top, beside one service.
fn beside_a_service(extra: &str) -> String {
    format!("{extra}\nservices:\n  web:\n    image: x\n")
}

/// Flow collections (`[[…]]`, `{a: {a: …}}`) nest as block ones do: refused past 128 levels alike,
/// before the YAML reader's own limit for them. 100 levels read.
#[test]
fn deep_flow_collections_are_refused_alike() {
    for (open, close) in [("[", "]"), ("{a: ", "}")] {
        let deep = beside_a_service(&format!(
            "x-deep: {}x{}",
            open.repeat(200),
            close.repeat(200)
        ));
        match read_on_a_small_stack(deep) {
            Err(ReadError::Syntax(why)) => {
                assert!(why.contains("deeper than 128"), "{open}: {why}");
            }
            other => panic!("{open}: not refused: {other:?}"),
        }
        let within = beside_a_service(&format!(
            "x-deep: {}x{}",
            open.repeat(100),
            close.repeat(100)
        ));
        assert!(read_on_a_small_stack(within).is_ok(), "{open}");
    }
}

/// A second document is refused by the pass itself, at its start: its aliases never add to the
/// first document's count, and a second document that only reuses the first one's anchor is refused
/// there too, before the YAML reader sees either.
#[test]
fn a_second_document_is_refused_by_the_pass() {
    let laughs = (1..=5).fold(
        "a0: &a0 [x, x, x, x, x, x, x, x, x, x]".to_owned(),
        |text, i| {
            let previous = format!("*a{}", i - 1);
            format!("{text}\na{i}: &a{i} [{}]", vec![previous; 10].join(", "))
        },
    );
    let second = format!("{}---\n{laughs}\n", beside_a_service(""));
    let reused = "x-app: &app\n  image: x\nservices:\n  web: *app\n---\nservices:\n  api: *app\n";
    for text in [second, reused.to_owned()] {
        assert_eq!(
            read_on_a_small_stack(text),
            Err(ReadError::Syntax(
                "the file holds more than one YAML document: keep one document in the file".into()
            ))
        );
    }
}

/// An alias's copy nests as deep as where it stands plus what it holds, and the pass counts it
/// so: a value nested 100 levels, copied 100 levels deep, is refused by the pass past 128 levels,
/// as a file that writes it out would be, before the YAML reader copies anything.
#[test]
fn the_depth_an_alias_adds_is_refused_by_the_pass() {
    let nested = |inner: &str| format!("{}{inner}{}", "[".repeat(100), "]".repeat(100));
    let deep = beside_a_service(&format!(
        "x-deep: &deep {}\nx-copy: {}",
        nested("x"),
        nested("*deep")
    ));
    assert_eq!(
        read_on_a_small_stack(deep),
        Err(ReadError::Syntax(
            "the file nests deeper than 128 levels, the most Ever One reads in a YAML file: nest \
             its values less deeply"
                .into()
        ))
    );
}

/// A Compose file is read under the limits every YAML file is read under: 256 KiB of text and
/// 50,000 nodes. The build reads the same file under the same limits.
#[test]
fn a_file_past_the_byte_or_node_limit_is_refused() {
    let large = beside_a_service(&format!("x-notes: {}", "x".repeat(300 << 10)));
    assert_eq!(
        read_yaml(&large).map(|_| ()),
        Err(ReadError::Syntax(
            "the file is larger than 256 KiB, the most Ever One reads in a YAML file: make it \
             smaller"
                .into()
        ))
    );
    let many = beside_a_service(&format!("x-list: [{}]", vec!["a"; 50_000].join(",")));
    assert_eq!(
        read_yaml(&many).map(|_| ()),
        Err(ReadError::Syntax(
            "the file holds more than 50000 YAML nodes, the most Ever One reads in a YAML file: \
             make it smaller"
                .into()
        ))
    );
}

/// One JSON shape for every source: the source's name is a string, and a replacement says who set
/// the variable beside it.
#[test]
fn every_source_has_one_json_shape() {
    let noted = |source: Source| {
        serde_json::to_value(Interpolated {
            path: "services.web.ports.0".into(),
            variable: "P".into(),
            source,
        })
        .unwrap()
    };
    assert_eq!(
        noted(Source::Given),
        serde_json::json!({ "path": "services.web.ports.0", "variable": "P", "source": "given" })
    );
    assert_eq!(
        noted(Source::Replacement {
            set_by: Setter::Dotenv
        }),
        serde_json::json!({ "path": "services.web.ports.0", "variable": "P",
                            "source": "replacement", "set_by": "dotenv" })
    );
}

/// A stack that merges one template (`<<: *app`) into each service: `entries` environment
/// variables in the template, `services` services merging it.
fn template_stack(entries: usize, services: usize) -> String {
    let environment = (0..entries)
        .map(|i| format!("    VAR_{i}: value-{i}\n"))
        .collect::<Vec<_>>()
        .concat();
    let merged = (0..services)
        .map(|i| format!("  w{i}:\n    <<: *app\n    command: run {i}\n"))
        .collect::<Vec<_>>()
        .concat();
    format!(
        "x-app: &app\n  image: example.com/app:1\n  restart: always\n  depends_on: [db, cache]\n  \
         environment:\n{environment}services:\n  db:\n    image: example.com/db:1\n  cache:\n    \
         image: example.com/cache:1\n{merged}"
    )
}

/// The bound grows with the file, and merge keys count in it: a template of 51 nodes merged into 20
/// services (1,020 nodes added) reads, each service with the template's keys; one of 2,011 nodes
/// merged into 30 services (60,330) is refused.
#[test]
fn a_template_merged_into_many_services_reads() {
    let read = read_yaml(&template_stack(20, 20)).unwrap();
    assert_eq!(read.services.len(), 22);
    let last = read.services.iter().find(|s| s.name == "w19").unwrap();
    assert_eq!(last.image.as_deref(), Some("example.com/app:1"));
    assert_eq!(last.environment.len(), 20);
    match read_yaml(&template_stack(1_000, 30)) {
        Err(ReadError::Syntax(why)) => assert!(why.contains("nodes"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
}

/// A template of 121 nodes (55 environment variables) merged into 90 workers, beside 30 plain
/// services of 40 nodes each: the workers first, or the plain services first.
fn workers_and_services(workers_first: bool) -> String {
    let lines = |n: usize, line: &dyn Fn(usize) -> String| (0..n).map(line).collect::<Vec<_>>();
    let environment = lines(55, &|i| format!("    VAR_{i}: value-{i}\n")).concat();
    let workers = lines(90, &|i| {
        format!("  w{i}:\n    <<: *app\n    command: run {i}\n")
    })
    .concat();
    let variables = lines(17, &|i| format!("      V{i}: v\n")).concat();
    let plain = lines(30, &|i| {
        format!("  p{i}:\n    image: example.com/p:1\n    environment:\n{variables}")
    })
    .concat();
    let (first, last) = if workers_first {
        (workers, plain)
    } else {
        (plain, workers)
    };
    format!(
        "x-app: &app\n  image: example.com/app:1\n  restart: always\n  depends_on: [db, cache]\n  \
         environment:\n{environment}services:\n  db:\n    image: example.com/db:1\n  cache:\n    \
         image: example.com/cache:1\n{first}{last}"
    )
}

/// The bound is checked once against the whole file, so where the aliases stand in it does not
/// matter: 90 workers merging a template of 121 nodes add 10,890 nodes, within ten times the 1,873
/// the file writes, with the workers first or last.
#[test]
fn where_the_aliases_stand_does_not_matter() {
    for workers_first in [true, false] {
        let read = read_yaml(&workers_and_services(workers_first)).map(|r| r.services.len());
        assert_eq!(
            read.as_ref().ok(),
            Some(&122),
            "workers first: {workers_first}: {read:?}"
        );
    }
}

/// The aliases' text counts too: one large scalar copied many times is refused, though it is one
/// node. Copies may add ten times the text the file writes, or 1 MiB for a smaller file: a 1 KiB
/// scalar copied 1,024 times (1 MiB) reads and 1,025 times is refused; a 128 KiB one copied 10
/// times (1.25 MiB) reads and 11 times is refused (a file holds at most 256 KiB).
#[test]
fn a_large_scalar_copied_many_times_is_refused() {
    let copies = |len: usize, n: usize| {
        format!(
            "x-a: &a {}\nx-b: [{}]\nservices:\n  web:\n    image: x\n",
            "x".repeat(len),
            vec!["*a"; n].join(", ")
        )
    };
    let refused = |len: usize, n: usize| {
        let read = read_yaml(&copies(len, n)).map(|_| ());
        assert!(
            matches!(&read, Err(ReadError::Syntax(why)) if why.contains("bytes")),
            "{len} bytes copied {n} times: {read:?}"
        );
    };
    refused(128 << 10, 11);
    assert!(read_yaml(&copies(128 << 10, 10)).is_ok());
    refused(1024, 1025);
    assert!(read_yaml(&copies(1024, 1024)).is_ok());
}

/// What aliases add has fixed ceilings too, whatever the file's size: at most 100,000 nodes and 16
/// MiB of text. 20,000 names copied 6 times (120,006 nodes, within ten times what the file writes)
/// are refused and 4 times (80,004) read. A file holds at most 256 KiB, so one whose aliases add
/// more than 2.5 MiB of text is always refused by the ratio at its end: the text ceiling stops the
/// pass early, at the first alias past it. Ten copies of a 128 KiB scalar (1.25 MiB) copied 12
/// times more (16.25 MiB in all) stop at the ceiling; 11 times (15 MiB) are refused by the ratio. A
/// file of 600,000 names (1.2 MB) copied 10 times, 6,000,010 nodes, is refused before anything is
/// read. A file under 256 KiB whose last alias passes the ceiling is read to that alias and refused
/// there, before anything is copied: 40,000 names (80 KB) copied 3 times (the time is the pass's
/// over the whole file).
#[test]
fn what_aliases_add_has_a_ceiling() {
    let list = |items: usize, copies: usize| {
        format!(
            "x-a: &a [{}]\nx-b: [{}]\nservices:\n  web:\n    image: x\n",
            vec!["a"; items].join(","),
            vec!["*a"; copies].join(",")
        )
    };
    let scalar = |copies: usize| {
        format!(
            "x-a: &a {}\nx-b: &b [{}]\nx-c: [{}]\nservices:\n  web:\n    image: x\n",
            "x".repeat(128 << 10),
            ["*a"; 10].join(","),
            vec!["*b"; copies].join(",")
        )
    };
    let refused = |text: &str, said: &str| {
        let read = read_yaml(text).map(|_| ());
        assert!(
            matches!(&read, Err(ReadError::Syntax(why)) if why.contains(said)),
            "{} bytes: {read:?}",
            text.len()
        );
    };
    refused(&list(20_000, 6), "more than 100000 nodes");
    assert!(read_yaml(&list(20_000, 4)).is_ok());
    refused(
        &scalar(12),
        "more than 16777216 bytes of text once copied, the most",
    );
    refused(&scalar(11), "times what the file writes");
    refused(&list(600_000, 10), "larger than 256 KiB");
    let late = list(40_000, 3);
    assert!(late.len() < 256 << 10, "{}", late.len());
    let started = Instant::now();
    refused(&late, "more than 100000 nodes");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}

/// One parser reads a Compose file: the one whose events the pass bounded. `yaml-rust2` (YAML 1.2)
/// ends a line only at `\n` and `\r`; `libyaml` (YAML 1.1) also ends one at U+0085, U+2028 and
/// U+2029. So a line that is a comment to the pass would be YAML to a second parser: a name it
/// never saw, or aliases it never counted. Here a thousand aliases of a thousand items, a million
/// values; a file of 20,000 of 20,000 is 400 million (about 30 GB) from 140 KB.
#[test]
fn what_the_pass_reads_as_a_comment_stays_a_comment() {
    let aliases = beside_a_service(&format!(
        "x-a: &a [{}]\n#\u{2028}x-b: [{}]",
        vec!["1"; 1000].join(", "),
        vec!["*a"; 1000].join(", ")
    ));
    let read = read_yaml(&aliases).unwrap();
    assert!(read.accounted().contains("x-a"), "{:?}", read.accounted());
    assert!(!read.accounted().contains("x-b"), "{:?}", read.accounted());
    for end in ['\u{85}', '\u{2028}', '\u{2029}'] {
        let hidden = beside_a_service(&format!("#{end}name: hidden"));
        assert_eq!(read_yaml(&hidden).unwrap().name, None, "{end:?}");
    }
}

/// 42 services, each merging one shared 120-variable `environment`: the merges add 10,206 nodes to
/// a file that writes 499. The build reads it, so this reader does too.
#[test]
fn a_stack_merging_a_shared_environment_into_each_service_reads() {
    let vars: Vec<String> = (1..=120).map(|i| format!("V{i}: a")).collect();
    let each = (1..=42)
        .map(|i| format!("  s{i}:\n    <<: *env\n    image: x\n"))
        .collect::<Vec<_>>()
        .concat();
    let text = format!(
        "x-env: &env\n  environment: {{{}}}\nservices:\n{each}",
        vars.join(", ")
    );
    let read = read_yaml(&text).unwrap();
    assert_eq!(read.services.len(), 42);
    assert_eq!(read.services[41].name, "s42");
}

/// One `ports` entry, alone in `web`.
fn entry(text: &str) -> String {
    format!("services:\n  web:\n    image: x\n    ports:\n      - \"{text}\"\n")
}

/// `:?` refuses a value set but empty, as Compose does, and reads the sample file only for a
/// variable nothing set. `?` refuses only an unset variable.
#[test]
fn a_required_variable_set_but_empty_is_refused() {
    let sample = Some("P=6000\n");
    for variables in [
        vars(&[("P", "")], Some("P=7000\n"), sample),
        vars(&[], Some("P=\n"), sample),
    ] {
        let read = read_yaml_with(&entry("${P:?set P}:80"), &variables).unwrap();
        assert_eq!(web(&read), vec![mapping(80, None, "tcp")], "{variables:?}");
        let message = finding_at(&read, 0);
        assert!(
            message.contains("`P` is required and has no value (the file says: set P)"),
            "{message}"
        );
        assert_eq!(
            read.interpolated,
            [] as [crate::compose::interpolate::Interpolated; 0]
        );
    }
    // Unset: the sample file, a guess.
    assert_eq!(
        read_ports(&entry("${P:?set P}:80"), &vars(&[], None, sample)),
        (vec![Some(6000)], from("P", Source::Sample))
    );
    // `?`: unset is refused, with the file's message; set is kept, even empty.
    let read = read_yaml_with(&entry("${P?need P}:80"), &vars(&[], None, None)).unwrap();
    let message = finding_at(&read, 0);
    assert!(
        message.contains("`P` is required and has no value (the file says: need P)"),
        "{message}"
    );
    assert_eq!(
        read_ports(
            &entry("${P?need P}:80"),
            &vars(&[], Some("P=7000\n"), sample)
        ),
        (vec![Some(7000)], from("P", Source::Dotenv))
    );
    let read = read_yaml_with(&entry("${P?need P}:80"), &vars(&[("P", "")], None, sample)).unwrap();
    let message = finding_at(&read, 0);
    assert!(
        message.starts_with("not a port once interpolated (`P` from the values given)"),
        "{message}"
    );
}

/// Text taken from a variable is checked, not only the port number: a host address must be an IP
/// address (or empty: [`an_empty_host_address_is_every_interface`]), a protocol `tcp` or `udp`, a
/// port digits only, a range `N-M` with `M` ≥ `N`. The long form alike, with a variable in
/// `host_ip` or `protocol`. What fails publishes nothing and is a finding.
#[test]
fn every_part_taken_from_a_variable_is_checked() {
    let given = |value: &str| vars(&[("V", value)], None, None);
    let at = |host_ip: &str, protocol: &str| PortMapping {
        target: 80,
        published: Some(8080),
        published_last: None,
        target_last: None,
        host_ip: (!host_ip.is_empty()).then(|| host_ip.to_owned()),
        protocol: protocol.into(),
    };
    let long = |key: &str| {
        format!(
            "services:\n  web:\n    image: x\n    ports:\n      - target: 80\n        published: 8080\n        {key}: \"${{V}}\"\n"
        )
    };
    let read = |text: &str, value: &str| read_yaml_with(text, &given(value)).unwrap();
    for (text, value, port) in [
        (entry("${V}:8080:80"), "127.0.0.1", at("127.0.0.1", "tcp")),
        (entry("${V}:8080:80"), "[::1]", at("::1", "tcp")),
        (entry("8080:80/${V}"), "udp", at("", "udp")),
        // A published range keeps its last port too.
        (
            entry("${V}:80"),
            "8080-8081",
            PortMapping {
                published_last: Some(8081),
                ..at("", "tcp")
            },
        ),
        (long("host_ip"), "127.0.0.1", at("127.0.0.1", "tcp")),
        (long("protocol"), "udp", at("", "udp")),
    ] {
        assert_eq!(web(&read(&text, value)), vec![port], "{text} with {value}");
    }
    let long_published = "services:\n  web:\n    image: x\n    ports:\n      - target: 80\n        published: \"${V}\"\n";
    for (text, value, kept) in [
        (entry("${V}:8080:80"), "anything", true),
        (entry("8080:80/${V}"), "sctp", false),
        (entry("${V}:80"), "8000-junk", true),
        (entry("${V}:80"), "8001-8000", true),
        (entry("${V}:80"), "+80", true),
        (entry("${V}:80"), "70000", true),
        (long("host_ip"), "anything", true),
        (long("protocol"), "sctp", false),
        (long_published.to_owned(), "+80", true),
    ] {
        let read = read(&text, value);
        let kept = if kept {
            vec![mapping(80, None, "tcp")]
        } else {
            vec![]
        };
        assert_eq!(web(&read), kept, "{text} with {value}");
        let message = finding_at(&read, 0);
        assert!(
            message.starts_with("not a port once interpolated (`V` from the values given)"),
            "{text} with {value}: {message}"
        );
    }
}

/// A long-form entry whose variable is in no part of its port (its `name`) keeps the port the file
/// writes, published as written, when that variable is left unresolved: Compose publishes it
/// whatever the name. A host address the file writes is kept with it. A host taken from a variable,
/// or one that is no IP address, keeps only the container port, unpublished: a port is never
/// published on more addresses than the file says.
#[test]
fn a_literal_published_port_is_kept_when_another_part_is_unresolved() {
    let on = |published: Option<u16>, host_ip: Option<&str>, protocol: &str| PortMapping {
        target: 80,
        published,
        published_last: None,
        target_last: None,
        host_ip: host_ip.map(str::to_owned),
        protocol: protocol.into(),
    };
    let only_the_container = "only the container port the file writes (80) is kept, unpublished";
    for (lines, port, kept) in [
        (
            "published: 8080\n        name: \"${N}\"",
            on(Some(8080), None, "tcp"),
            "the port the file writes (8080:80) is kept",
        ),
        (
            "published: \"8080\"\n        protocol: udp\n        name: \"${N}\"",
            on(Some(8080), None, "udp"),
            "the port the file writes (8080:80/udp) is kept",
        ),
        (
            "published: 8080\n        host_ip: 127.0.0.1\n        name: \"${N}\"",
            on(Some(8080), Some("127.0.0.1"), "tcp"),
            "the port the file writes (127.0.0.1:8080:80) is kept",
        ),
        (
            "published: 8080\n        host_ip: \"${IP}\"",
            on(None, None, "tcp"),
            only_the_container,
        ),
        (
            "published: 8080\n        host_ip: localhost\n        name: \"${N}\"",
            on(None, None, "tcp"),
            only_the_container,
        ),
    ] {
        let text = format!(
            "services:\n  web:\n    image: x\n    ports:\n      - target: 80\n        {lines}\n"
        );
        for read in [
            read_yaml(&text).unwrap(),
            read_yaml_with(&text, &Variables::default()).unwrap(),
        ] {
            assert_eq!(web(&read), vec![port.clone()], "{lines}");
            let message = finding_at(&read, 0);
            assert!(message.contains(kept), "{lines}: {message}");
        }
    }
}

/// An empty host address taken from a variable binds every interface, as Compose reads it: the port
/// is published with no host address, as a file that writes `:8080:80`, or an empty `host_ip`, is
/// read. The long form alike.
#[test]
fn an_empty_host_address_is_every_interface() {
    let long = |host_ip: &str| {
        format!(
            "services:\n  web:\n    image: x\n    ports:\n      - target: 80\n        published: 8080\n        host_ip: \"{host_ip}\"\n"
        )
    };
    let every_interface = vec![mapping(80, Some(8080), "tcp")];
    for text in [entry("${V}:8080:80"), long("${V}")] {
        let read = read_yaml_with(&text, &vars(&[("V", "")], None, None)).unwrap();
        assert_eq!(web(&read), every_interface, "{text}");
        assert!(
            read.findings
                .iter()
                .all(|f| !f.path.starts_with("services.web.ports")),
            "{text}: {:?}",
            read.findings
        );
    }
    for text in [entry(":8080:80"), long("")] {
        assert_eq!(web(&read_yaml(&text).unwrap()), every_interface, "{text}");
    }
}

/// `${VAR:+word}` and `${VAR+word}` give the file's own word when the variable is set, noted as the
/// file's with the source that set it, or as the sample's guess when only the sample sets it; `:+`
/// needs a value that is not empty, `+` any. With the variable unset the entry is no port, and the
/// message has no empty list of variables.
#[test]
fn a_replacement_is_noted_as_the_files_word() {
    for (text, variables, set_by) in [
        (
            "${P:+8080}:80",
            vars(&[], Some("P=1\n"), None),
            Setter::Dotenv,
        ),
        (
            "${P+8080}:80",
            vars(&[("P", "")], None, None),
            Setter::Given,
        ),
    ] {
        assert_eq!(
            read_ports(&entry(text), &variables),
            (vec![Some(8080)], from("P", Source::Replacement { set_by })),
            "{text}"
        );
    }
    assert_eq!(
        read_ports(&entry("${P:+8080}:80"), &vars(&[], None, Some("P=1\n"))),
        (vec![Some(8080)], from("P", Source::Sample))
    );
    for (text, variables) in [
        ("${P:+8080}:80", vars(&[], None, None)),
        ("${P:+8080}:80", vars(&[("P", "")], None, Some("P=1\n"))),
        ("${P+8080}:80", vars(&[], None, None)),
    ] {
        let read = read_yaml_with(&entry(text), &variables).unwrap();
        assert_eq!(web(&read), vec![mapping(80, None, "tcp")], "{text}");
        let message = finding_at(&read, 0);
        assert!(
            message.starts_with("not a port once interpolated; only the container port"),
            "{text}: {message}"
        );
    }
}

/// A replacement's note names both forms that give the file's word, and the source that set the
/// variable, so a report says why the word was given.
#[test]
fn a_replacement_says_both_forms_and_who_set_it() {
    for (variables, setter) in [
        (vars(&[("P", "1")], None, None), "the values given"),
        (vars(&[], Some("P=1\n"), None), "`.env`"),
    ] {
        let read = read_yaml_with(&entry("${P+8080}:80"), &variables).unwrap();
        let said = read.interpolated[0].source.said();
        for part in ["`${VAR:+word}`", "`${VAR+word}`", setter] {
            assert!(said.contains(part), "{part} in {said}");
        }
    }
}

/// `.env` is read as Compose reads it: `export`, double and single quotes, a ` #` comment after an
/// unquoted value, CRLF line ends, the last line naming a variable winning. A comment line, or
/// another variable whose name starts the same, is not the variable; a `#` with no space before it
/// is part of the value.
#[test]
fn dotenv_lines_are_read_as_compose_reads_them() {
    for dotenv in [
        "export P=8080\n",
        "P=\"8080\"\n",
        "P='8080' # quoted\n",
        "P=8080 # the web port\n",
        "P=1\nP=8080\n",
        "OTHER=1\r\nP=8080\r\n",
        "# P=9000\nP=8080",
    ] {
        assert_eq!(
            read_ports(&entry("${P}:80"), &vars(&[], Some(dotenv), None)),
            (vec![Some(8080)], from("P", Source::Dotenv)),
            "{dotenv:?}"
        );
    }
    let read = read_yaml_with(&entry("${P}:80"), &vars(&[], Some("P=8080#x\n"), None)).unwrap();
    let message = finding_at(&read, 0);
    assert!(
        message.starts_with("not a port once interpolated (`P` from `.env`)"),
        "{message}"
    );
    let others = "# P=8080\nPORT=8080\nexport P_X=8080\n";
    let read = read_yaml_with(&entry("${P}:80"), &vars(&[], Some(others), None)).unwrap();
    let message = finding_at(&read, 0);
    assert!(message.starts_with("`P` has no value"), "{message}");
}

/// What Compose does not read is no port, and a finding that names the case: a `$` at the end, a
/// `${` never closed, a name that starts with a digit, an operator Compose does not know, a `$`
/// with no name. A `$$` is a `$` once read, so `${P}$$:80` is no published port, and a value is
/// never unescaped. The container port the file writes is kept, unpublished, when it has none of
/// these.
#[test]
fn forms_compose_does_not_read_and_escapes_are_no_port() {
    let variables = vars(&[("P", "8080"), ("A", "8080"), ("D", "80$$80")], None, None);
    let not_read = "an interpolation Compose does not read: ";
    let no_name = format!("{not_read}a `$` with no name after it");
    let never_closed = format!("{not_read}a `${{` never closed");
    let bad_name = format!("{not_read}a name that is not one in `${{…}}`");
    let bad_operator = format!("{not_read}an operator it does not know in `${{A…}}`");
    for (text, said, kept) in [
        ("8080:80$", no_name.as_str(), false),
        ("${P:80", never_closed.as_str(), false),
        ("${1A}:80", bad_name.as_str(), true),
        ("${A%b}:80", bad_operator.as_str(), true),
        ("$-:80", no_name.as_str(), true),
        ("${P}$$:80", "not a port once interpolated (`P` from", true),
        ("${D}:80", "not a port once interpolated (`D` from", true),
        (
            "8080:80$$${P}",
            "not a port once interpolated (`P` from",
            false,
        ),
    ] {
        let read = read_yaml_with(&entry(text), &variables).unwrap();
        let kept = if kept {
            vec![mapping(80, None, "tcp")]
        } else {
            vec![]
        };
        assert_eq!(web(&read), kept, "{text}");
        let message = finding_at(&read, 0);
        assert!(message.starts_with(said), "{text}: {message}");
        assert!(!message.contains("8080"), "{text}: {message}");
    }
}
