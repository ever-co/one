//! The fixture corpus (spec 083 / H62 plan §11): fourteen repositories under
//! `crates/plugins/deploy-flow/fixtures/repos/`, each with its expected detection in
//! `fixtures/expected/<name>.json`. `UPDATE_GOLDEN=1 cargo test -p ever-one-build-detect` rewrites
//! the expected files; review the diff before committing it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point"
)]

use std::path::{Path, PathBuf};

#[cfg(windows)]
use ever_one_build_detect::DirTree;
use ever_one_build_detect::{
    Analysis, Budget, Builder, FileTree, Finding, Kind, Level, MemoryTree, Next, Options, Part,
    StackFiles, analyze, builtin,
};

const NAMES: [&str; 15] = [
    "compose-stack",
    "django-app",
    "dockerfile-app",
    "env-sentinel",
    "express-api",
    "fastapi-app",
    "go-service",
    "hostile",
    "html-site",
    "many-manifests",
    "nextjs-app",
    "pnpm-monorepo",
    "private-app",
    "unknown-layout",
    "vite-spa",
];

/// The value every `env-sentinel` sample value holds.
const SENTINEL: &str = "EVER-SENTINEL-H62-a9f3";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugins/deploy-flow/fixtures")
}

fn tree(name: &str) -> MemoryTree {
    MemoryTree::from_dir(&fixtures().join("repos").join(name)).unwrap()
}

async fn detect(name: &str, options: &Options) -> Analysis {
    analyze(&tree(name), &builtin().unwrap(), options)
        .await
        .unwrap()
}

/// Every fixture's detection is its expected one, within the read bounds.
#[tokio::test]
async fn every_fixture_answers_its_expected_detection() {
    let mut found: Vec<String> = std::fs::read_dir(fixtures().join("repos"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    assert_eq!(
        found, NAMES,
        "the corpus is the fourteen repositories of plan §11 and the hostile one"
    );
    let update = std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1");
    let mut wrong = Vec::new();
    for name in NAMES {
        let analysis = detect(name, &Options::default()).await;
        let budget = Budget::default();
        assert!(
            analysis.read.files <= budget.files,
            "{name}: {:?}",
            analysis.read
        );
        assert!(
            analysis.read.bytes <= budget.bytes,
            "{name}: {:?}",
            analysis.read
        );
        let mut got = serde_json::to_value(&analysis).unwrap();
        got["read"]["ms"] = 0.into();
        let path = fixtures().join("expected").join(format!("{name}.json"));
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut text = serde_json::to_string_pretty(&got).unwrap();
            text.push('\n');
            std::fs::write(&path, text).unwrap();
            continue;
        }
        let want: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if got != want {
            wrong.push(format!(
                "{name}:\n{}",
                serde_json::to_string_pretty(&got).unwrap()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A-H62-6 at the detector: no value of the sample file leaves it (the sentinel is in no part of
/// the detection, its JSON or its `Debug`), while the names are (the control), and the fixture
/// did hold the sentinel.
#[tokio::test]
async fn the_sentinel_never_leaves_the_detector() {
    let input = tree("env-sentinel");
    let sample = input.read(".env.example", 65_536).await.unwrap().unwrap();
    assert!(
        String::from_utf8(sample).unwrap().contains(SENTINEL),
        "the control: the input holds it"
    );
    let analysis = detect("env-sentinel", &Options::default()).await;
    let wire = serde_json::to_string(&analysis).unwrap();
    let shown = format!("{analysis:?}");
    for out in [&wire, &shown] {
        assert!(!out.contains(SENTINEL), "{out}");
        assert!(!out.contains("hello"), "{out}");
        for name in ["API_TOKEN", "GREETING", "CERT", "OWNER", "DATABASE_URL"] {
            assert!(out.contains(name), "{name} is listed: {out}");
        }
    }
    assert_eq!(
        analysis.port,
        Some(4000),
        "the PORT number is the one value kept"
    );
}

/// Review fixes on hostile input: manifests that cannot be read (not valid, larger than a read
/// allows, not UTF-8, nested too deep) are said and the detection is never `ready`; a version file
/// that is not a version never reaches the plan; a CRLF sample file with a single-quoted value
/// over several lines yields names only, at most 500 of them, the rest counted. `express-api` is
/// the control (`ready`, no finding).
#[tokio::test]
async fn hostile_input_is_said_never_ready_and_never_leaks() {
    let analysis = detect("hostile", &Options::default()).await;
    let unreadable: Vec<&str> = analysis
        .findings
        .iter()
        .filter(|f| f.code == "detect.manifest_unreadable")
        .map(|f| f.subject.as_str())
        .collect();
    assert_eq!(
        unreadable,
        [
            "package.json",
            "pyproject.toml",
            "requirements.txt",
            "Pipfile"
        ]
    );
    assert!(
        !analysis.next_actions.contains(&Next::Ready),
        "{:?}",
        analysis.next_actions
    );
    assert!(analysis.next_actions.contains(&Next::SetBuild));
    assert!(!analysis.plan.versions.contains_key("node"));
    let wire = serde_json::to_string(&analysis).unwrap();
    for leaked in ["curl", "MIIBszCCAVmgAwIBAgIUQ", "x1\"", "flask==3"] {
        assert!(!wire.contains(leaked), "{leaked}: {wire}");
    }
    assert_eq!(analysis.variables.len(), 500);
    assert!(analysis.variables.iter().any(|v| v.name == "CERT"));
    assert!(
        analysis
            .findings
            .iter()
            .any(|f| f.code == "detect.variables_truncated")
    );
    assert!(
        analysis
            .read
            .skipped
            .iter()
            .any(|s| s == "requirements.txt")
    );
    let control = detect("express-api", &Options::default()).await;
    assert!(control.findings.is_empty(), "{:?}", control.findings);
    assert_eq!(control.next_actions, [Next::Ready]);
}

#[tokio::test]
async fn a_monorepo_asks_for_a_root_and_reads_the_one_it_is_given() {
    let asked = detect("pnpm-monorepo", &Options::default()).await;
    assert!(asked.monorepo);
    assert_eq!(asked.root, None);
    assert_eq!(asked.next_actions, [Next::PickRoot]);
    let runnable: Vec<&str> = asked
        .roots
        .iter()
        .filter(|r| r.runnable)
        .map(|r| r.path.as_str())
        .collect();
    assert_eq!(runnable, ["apps/api", "apps/web"]);

    let web = detect(
        "pnpm-monorepo",
        &Options {
            root: Some("apps/web".into()),
            ..Options::default()
        },
    )
    .await;
    assert_eq!(web.root.as_deref(), Some("apps/web"));
    assert_eq!(web.kind, Some(Kind::App));
    assert_eq!(web.builder, Some(Builder::Detect));
    assert_eq!(web.framework.as_deref(), Some("nextjs"));
    // The lock file and the Node.js version live at the repository's root.
    assert_eq!(web.plan.package_manager.as_deref(), Some("pnpm"));
    assert_eq!(
        web.plan.install.as_deref(),
        Some("pnpm install --frozen-lockfile")
    );
    assert_eq!(web.plan.versions["node"], "22");
    assert_eq!(web.next_actions, [Next::Ready]);
    assert!(
        web.evidence
            .iter()
            .any(|e| e.file == "apps/web/package.json" && e.decided.contains("nextjs")),
        "{:?}",
        web.evidence
    );

    let missing = detect(
        "pnpm-monorepo",
        &Options {
            root: Some("apps/nope".into()),
            ..Options::default()
        },
    )
    .await;
    assert_eq!(missing.findings[0].code, "detect.root_missing");
    assert_eq!(missing.kind, None);
}

#[tokio::test]
async fn sixty_manifests_list_twenty_roots_within_the_read_budget() {
    let analysis = detect("many-manifests", &Options::default()).await;
    assert_eq!(analysis.roots.len(), 20);
    assert!(analysis.roots_truncated);
    assert!(analysis.read.files <= 40, "{:?}", analysis.read);
    // With a budget of 10 files the detection still answers, and says it stopped.
    let small = analyze(
        &tree("many-manifests"),
        &builtin().unwrap(),
        &Options {
            budget: Budget {
                files: 10,
                ..Budget::default()
            },
            ..Options::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(small.read.files, 10);
    assert!(
        small
            .findings
            .iter()
            .any(|f| f.code == "detect.budget_spent"),
        "{:?}",
        small.findings
    );
}

#[tokio::test]
async fn a_chosen_port_wins_and_the_dockerfile_builds() {
    let chosen = detect(
        "express-api",
        &Options {
            port: Some(9000),
            ..Options::default()
        },
    )
    .await;
    assert_eq!(chosen.port, Some(9000));
    let docker = detect("dockerfile-app", &Options::default()).await;
    assert_eq!(docker.builder, Some(Builder::Dockerfile));
    assert_eq!(docker.port, Some(8080), "EXPOSE over the language's 3000");
    assert_eq!(docker.framework.as_deref(), Some("express"));
    assert!(docker.plan.start.is_none(), "the Dockerfile starts it");
}

/// The analysis of `files`, with `options`.
async fn detect_files(files: &[(&str, &str)], options: &Options) -> Analysis {
    let tree = files.iter().fold(MemoryTree::new(), |tree, (path, text)| {
        tree.with(*path, *text)
    });
    analyze(&tree, &builtin().unwrap(), options).await.unwrap()
}

/// The `detect.builder_unavailable` blocker of `analysis`, on `subject`.
fn unavailable<'a>(analysis: &'a Analysis, subject: &str) -> &'a Finding {
    let found = analysis
        .findings
        .iter()
        .find(|f| f.code == "detect.builder_unavailable")
        .unwrap_or_else(|| panic!("a blocker: {:?}", analysis.findings));
    assert!(found.is_blocker());
    assert_eq!(found.subject, subject);
    assert_eq!(found.next, Some(Next::SetBuild));
    found
}

/// `builder`, asked.
fn asked(builder: Builder) -> Options {
    Options {
        builder: Some(builder),
        ..Options::default()
    }
}

/// Only a builder that gives a build is offered, the static server for a plan with an output
/// directory and the detector's Dockerfile for a plan with a start command; one asked that gives
/// none is a blocker, and the rules' builder stays.
#[tokio::test]
async fn a_builder_that_gives_no_build_is_never_offered_and_refused() {
    let node = detect("express-api", &Options::default()).await;
    assert_eq!(node.builders, [Builder::Detect]);
    assert_eq!(
        (node.builder, node.port),
        (Some(Builder::Detect), Some(3000))
    );
    assert_eq!(node.detected_builder, None, "nothing was asked");

    // A Node server has no folder of files to serve: never a static site.
    let refused = detect("express-api", &asked(Builder::Static)).await;
    assert_eq!(
        (refused.kind, refused.builder, refused.port),
        (Some(Kind::App), Some(Builder::Detect), Some(3000))
    );
    assert!(
        unavailable(&refused, "static")
            .fix
            .contains("output directory")
    );
    // A static framework's site has no start command: never the detector's Dockerfile.
    let spa = detect("vite-spa", &Options::default()).await;
    assert_eq!(spa.builders, [Builder::Static]);
    let refused = detect("vite-spa", &asked(Builder::Detect)).await;
    assert_eq!(
        (refused.kind, refused.builder, refused.port),
        (Some(Kind::Static), Some(Builder::Static), Some(8080))
    );
    assert!(
        unavailable(&refused, "detect")
            .fix
            .contains("start command")
    );
}

/// A builder asked as the caller's setting (a resource's build strategy, in the builds preview) is
/// taken, not refused: the refusal and the `set_build` only it asked for are left out, and the rest
/// is as the rules have it. Another finding's `set_build` stays.
#[tokio::test]
async fn a_builder_taken_as_the_setting_leaves_no_refusal() {
    let rules = detect("vite-spa", &Options::default()).await;
    let mut taken = detect("vite-spa", &asked(Builder::Detect)).await;
    unavailable(&taken, "detect");
    assert!(taken.next_actions.contains(&Next::SetBuild));
    taken.accept_builder_asked();
    assert_eq!(taken.findings, rules.findings);
    assert_eq!(taken.next_actions, rules.next_actions);
    assert_eq!(taken.next_actions, [Next::Ready]);
    assert_eq!(taken.builder, Some(Builder::Static));

    let mut kept = detect("vite-spa", &asked(Builder::Detect)).await;
    let other = Finding::blocker(
        "detect.other",
        "repository",
        "another reason to set the build",
    )
    .with_next(Next::SetBuild);
    kept.findings.push(other.clone());
    kept.accept_builder_asked();
    assert_eq!(kept.findings.last(), Some(&other));
    assert!(
        kept.findings
            .iter()
            .all(|f| f.code != "detect.builder_unavailable")
    );
    assert!(kept.next_actions.contains(&Next::SetBuild));
    assert!(!kept.next_actions.contains(&Next::Ready));

    // Nothing refused: nothing changes.
    let mut same = detect("express-api", &asked(Builder::Detect)).await;
    let before = (same.findings.clone(), same.next_actions.clone());
    same.accept_builder_asked();
    assert_eq!((same.findings, same.next_actions), before);
}

/// Where the directory's own builder is its Dockerfile, a strategy it does not offer is taken as
/// the setting all the same, but its refusal stays, as a warning. The Dockerfile's plan is empty,
/// so the build has only the resource's own commands: a manifest with no start script, `strategy:
/// detect` and a start command write a Dockerfile with no install step. A warning keeps nothing
/// from `ready`.
#[tokio::test]
async fn a_strategy_taken_beside_the_directorys_own_dockerfile_stays_said() {
    let files = [
        (
            "Dockerfile",
            "FROM node:22\nCOPY . .\nRUN npm ci\nEXPOSE 3000\nCMD [\"node\", \"api.js\"]\n",
        ),
        (
            "package.json",
            r#"{ "name": "api", "scripts": { "build": "tsc" } }"#,
        ),
    ];
    let rules = detect_files(&files, &Options::default()).await;
    assert_eq!(rules.builder, Some(Builder::Dockerfile));
    assert_eq!(
        rules.builders,
        [Builder::Dockerfile],
        "no start script and no folder to serve: only its own Dockerfile"
    );
    for (strategy, subject) in [(Builder::Detect, "detect"), (Builder::Static, "static")] {
        let mut taken = detect_files(&files, &asked(strategy)).await;
        unavailable(&taken, subject);
        taken.accept_builder_asked();
        let said: Vec<_> = taken
            .findings
            .iter()
            .filter(|f| f.code == "detect.builder_unavailable")
            .collect();
        assert_eq!(said.len(), 1, "{subject}: {:?}", taken.findings);
        assert_eq!(
            (said[0].level, said[0].subject.as_str()),
            (Level::Warning, subject)
        );
        assert!(
            said[0].fix.contains("its own Dockerfile")
                && said[0].fix.contains(&format!("`{subject}` strategy")),
            "{}",
            said[0].fix
        );
        // A static site is served from an output directory, a setting and not a command: the advice
        // names it.
        assert_eq!(
            said[0].fix.contains("`output_dir`"),
            subject == "static",
            "{subject}: {}",
            said[0].fix
        );
        assert_eq!(
            taken.next_actions,
            [Next::Ready],
            "{subject}: a warning keeps nothing from ready"
        );
        assert_eq!(taken.builder, Some(Builder::Dockerfile));
        // Once the resource has what the strategy builds with, it is said as information only (the
        // builds preview's e2e test shows the settings that do it).
        taken.accept_builder_settings();
        let levels: Vec<_> = taken
            .findings
            .iter()
            .filter(|f| f.code == "detect.builder_unavailable")
            .map(|f| f.level)
            .collect();
        assert_eq!(levels, [Level::Info], "{subject}");
        assert_eq!(taken.next_actions, [Next::Ready], "{subject}");
    }
}

/// Beside the directory's own Dockerfile, a `detect` strategy the directory offers too (a start
/// script) is the detector's build, not the resource's commands alone. The detector's plan installs
/// and starts it, so nothing is said of the Dockerfile it passes over: the warning above is for a
/// strategy the directory does not offer. Its builder is `detect`, which the Sources tab says as "a
/// Dockerfile written from what the repository is".
#[tokio::test]
async fn a_detect_strategy_the_directory_offers_beside_its_dockerfile_says_nothing_of_it() {
    let rules = detect("dockerfile-app", &Options::default()).await;
    assert_eq!(rules.builder, Some(Builder::Dockerfile));
    assert_eq!(rules.builders, [Builder::Dockerfile, Builder::Detect]);
    let mut taken = detect("dockerfile-app", &asked(Builder::Detect)).await;
    // What the builds preview does with a resource's strategy, and with its settings.
    taken.accept_builder_asked();
    taken.accept_builder_settings();
    assert!(
        taken
            .findings
            .iter()
            .all(|f| f.code != "detect.builder_unavailable"),
        "{:?}",
        taken.findings
    );
    assert_eq!(taken.builder, Some(Builder::Detect));
    assert_eq!(taken.detected_builder, Some(Builder::Dockerfile));
    assert!(
        taken.plan.install.is_some() && taken.plan.start.is_some(),
        "the detector's plan installs and starts it: {:?}",
        taken.plan
    );
}

/// Spec 083 / H62: a builder asked for takes the rules' place, and the kind, the plan and the port
/// follow it; one the directory cannot be built by is a blocker and changes nothing.
#[tokio::test]
async fn a_builder_asked_takes_the_rules_place_and_the_port_follows() {
    let node = detect("express-api", &Options::default()).await;
    // A static framework's site beside a Dockerfile, as a static site: the static server's port,
    // its output folder, and no start command of its own.
    let files = [
        ("Dockerfile", "FROM node:22\nEXPOSE 3000\n"),
        (
            "package.json",
            r#"{ "name": "site", "scripts": { "build": "vite build" }, "devDependencies": { "vite": "5.0.0" } }"#,
        ),
        ("index.html", "<div id=\"app\"></div>\n"),
    ];
    let built = detect_files(&files, &Options::default()).await;
    assert_eq!(built.builder, Some(Builder::Dockerfile));
    assert_eq!(built.builders, [Builder::Dockerfile, Builder::Static]);
    let site = detect_files(&files, &asked(Builder::Static)).await;
    assert_eq!(site.kind, Some(Kind::Static));
    assert_eq!(site.builder, Some(Builder::Static));
    assert_eq!(site.detected_builder, Some(Builder::Dockerfile));
    assert_eq!(site.port, Some(8080));
    assert_eq!(site.plan.static_output.as_deref(), Some("dist"));
    assert!(site.plan.start.is_none(), "{:?}", site.plan);
    assert!(
        site.evidence.iter().any(
            |e| e.decided == "builder static: chosen, in place of dockerfile"
                && e.part == Some(Part::Kind)
        ),
        "{:?}",
        site.evidence
    );
    assert!(
        site.findings.iter().all(|f| !f.is_blocker()),
        "{:?}",
        site.findings
    );

    // A Dockerfile app built by the detector: its EXPOSE does not decide the port.
    let docker = detect("dockerfile-app", &Options::default()).await;
    assert_eq!(docker.builders, [Builder::Dockerfile, Builder::Detect]);
    let detected = detect("dockerfile-app", &asked(Builder::Detect)).await;
    assert_eq!(detected.kind, Some(Kind::App));
    assert_eq!(detected.builder, Some(Builder::Detect));
    assert_eq!(detected.detected_builder, Some(Builder::Dockerfile));
    assert_eq!(
        detected.port,
        Some(3000),
        "the framework's, not the EXPOSE's 8080"
    );
    assert!(
        detected.plan.start.is_some(),
        "the detector's plan starts it"
    );

    // The rules' own builder, asked: taken, said as asked, nothing else changes.
    let same = detect("express-api", &asked(Builder::Detect)).await;
    assert_eq!(same.detected_builder, Some(Builder::Detect));
    assert_eq!((same.kind, same.port), (node.kind, node.port));
    assert!(
        !same
            .evidence
            .iter()
            .any(|e| e.decided.contains("chosen, in place"))
    );

    // No Dockerfile to build from, and a stack: a blocker each, and the rules' builder stays.
    let no_dockerfile = detect("express-api", &asked(Builder::Dockerfile)).await;
    assert_eq!(no_dockerfile.builder, Some(Builder::Detect));
    assert_eq!(no_dockerfile.detected_builder, None);
    unavailable(&no_dockerfile, "dockerfile");
    assert!(no_dockerfile.next_actions.contains(&Next::SetBuild));
    let stack = detect("compose-stack", &asked(Builder::Static)).await;
    assert_eq!(stack.builders, Vec::<ever_one_build_detect::Builder>::new());
    assert_eq!(stack.builder, Some(Builder::Stack));
    assert!(
        stack
            .findings
            .iter()
            .any(|f| f.code == "detect.builder_unavailable" && f.fix.contains("stack file")),
        "{:?}",
        stack.findings
    );
}

/// Spec 083 / H62: each piece of evidence says which part of the detection it decided, so the
/// deploy screen names the file beside that part. The port's is the Dockerfile (its `EXPOSE`), the
/// database's the manifest that lists the driver and the sample file that names the variable, the
/// kind's the framework's files. A file the reading skipped decides no part.
#[tokio::test]
async fn each_piece_of_evidence_says_the_part_it_decided() {
    let has = |a: &Analysis, part: Part, file: &str, decided: &str| {
        a.evidence
            .iter()
            .any(|e| e.part == Some(part) && e.file == file && e.decided == decided)
    };
    let docker = detect("dockerfile-app", &Options::default()).await;
    assert!(
        has(
            &docker,
            Part::Port,
            "Dockerfile",
            "port 8080: its first EXPOSE"
        ),
        "{:?}",
        docker.evidence
    );
    let django = detect("django-app", &Options::default()).await;
    for (part, file, decided) in [
        (
            Part::Database,
            "requirements.txt",
            "database postgres: dependency psycopg2-binary",
        ),
        (
            Part::Database,
            ".env.example",
            "database postgres: variable DATABASE_URL",
        ),
        (Part::Variables, ".env.example", "variable names: 4"),
        (Part::Kind, "manage.py", "django: exists"),
    ] {
        assert!(
            has(&django, part, file, decided),
            "{part:?} {file}: {:?}",
            django.evidence
        );
    }
    let skipped = analyze(
        &MemoryTree::new()
            .with(
                "package.json",
                r#"{ "scripts": { "start": "node index.js" } }"#,
            )
            .with(".nvmrc", format!("22{}", " ".repeat(300 * 1024))),
        &builtin().unwrap(),
        &Options::default(),
    )
    .await
    .unwrap();
    let nvmrc = skipped.evidence.iter().find(|e| e.file == ".nvmrc");
    assert!(
        nvmrc.is_some_and(|e| e.part.is_none() && e.decided.starts_with("skipped")),
        "{:?}",
        skipped.evidence
    );
}

/// A file the folder lists but that cannot be opened (another program holds it without sharing,
/// here) is a finding the plan shows, never an absent file. Otherwise an unreadable `Dockerfile`
/// would still choose the builder by its name while what it says (the port it exposes) would go
/// unread without a word, and the detection would be `ready`. The control: the same folder, the
/// file free again, builds from its Dockerfile on its port, with no such finding.
#[cfg(windows)]
#[tokio::test]
async fn a_file_that_cannot_be_opened_is_a_finding_never_an_absent_file() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let dir = std::env::temp_dir().join(format!("build-detect-n2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let source = fixtures().join("repos").join("dockerfile-app");
    for entry in std::fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
    }
    let tree = DirTree::new(&dir);
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(dir.join("Dockerfile"))
        .unwrap();
    let analysis = analyze(&tree, &builtin().unwrap(), &Options::default())
        .await
        .unwrap();
    let said = analysis
        .findings
        .iter()
        .find(|f| f.code == "detect.file_unreadable");
    assert!(
        said.is_some_and(
            |f| f.subject == "Dockerfile" && f.fix.contains("could not be read: `Dockerfile`")
        ),
        "the plan shows it: {:?} (builder {:?})",
        analysis.findings,
        analysis.builder
    );
    assert!(
        !analysis.next_actions.contains(&Next::Ready),
        "not ready: {:?}",
        analysis.next_actions
    );
    drop(held);
    let free = analyze(&tree, &builtin().unwrap(), &Options::default())
        .await
        .unwrap();
    assert_eq!(free.builder, Some(Builder::Dockerfile), "the control");
    assert_eq!(free.port, Some(8080), "the control: its EXPOSE");
    assert!(
        free.findings
            .iter()
            .all(|f| f.code != "detect.file_unreadable"),
        "{:?}",
        free.findings
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A Dockerfile with no `EXPOSE` and no manifest is an app with no port (a worker, which the plan
/// gives no route), with or without an `index.html`: the static server is never assumed for a
/// Dockerfile build, and the port is still asked for. Read as a static site's plan on the static
/// server's 8080, a worker image would get a route to a port nothing listens on. The controls: its
/// `EXPOSE`, a `PORT` in its sample file, and an `index.html` with no Dockerfile.
#[tokio::test]
async fn a_dockerfile_with_no_expose_is_a_worker_never_the_static_server() {
    let worker = "FROM alpine:3.21\nCOPY worker.sh /worker.sh\nCMD [\"/worker.sh\"]\n";
    let run = |tree: MemoryTree| async move {
        analyze(&tree, &builtin().unwrap(), &Options::default())
            .await
            .unwrap()
    };
    let only = run(MemoryTree::new()
        .with("Dockerfile", worker)
        .with("worker.sh", "#!/bin/sh\nexec sleep 1\n"))
    .await;
    assert_eq!(only.kind, Some(Kind::App));
    assert_eq!(only.builder, Some(Builder::Dockerfile));
    assert_eq!(only.port, None, "no port: a worker");
    assert_eq!(only.plan.language, None, "not the static server's plan");
    assert!(
        only.evidence
            .iter()
            .all(|e| !e.decided.starts_with("port ")),
        "{:?}",
        only.evidence
    );
    assert!(
        only.next_actions.contains(&Next::PickPort),
        "the port may still be given: {:?}",
        only.next_actions
    );
    // Said as a finding, since the console does not show `next_actions`. A folder with an
    // `index.html` is usually a web server's image whose `EXPOSE` is its base image's, which is not
    // read.
    let no_port = |a: &Analysis| {
        a.findings
            .iter()
            .filter(|f| f.code == "detect.no_port")
            .cloned()
            .collect::<Vec<_>>()
    };
    let said = no_port(&only);
    assert_eq!(said.len(), 1, "{:?}", only.findings);
    assert!(!said[0].is_blocker(), "a warning: {:?}", said[0]);
    assert_eq!(said[0].level, Level::Warning);
    assert_eq!(said[0].subject, "Dockerfile");
    assert_eq!(said[0].next, Some(Next::PickPort));
    for words in [
        "worker",
        "no address",
        "inherited from the base image is not read",
    ] {
        assert!(said[0].fix.contains(words), "{words}: {}", said[0].fix);
    }
    let site = run(MemoryTree::new()
        .with("Dockerfile", worker)
        .with("index.html", "<h1>hi</h1>\n"))
    .await;
    assert_eq!(site.builder, Some(Builder::Dockerfile));
    assert_eq!(
        site.port, None,
        "the static server is never assumed for a Dockerfile"
    );
    assert_eq!(no_port(&site).len(), 1, "{:?}", site.findings);
    let exposed = run(MemoryTree::new().with("Dockerfile", format!("{worker}EXPOSE 9090\n"))).await;
    assert_eq!(exposed.port, Some(9090), "the control: its EXPOSE");
    assert!(no_port(&exposed).is_empty(), "{:?}", exposed.findings);
    let sampled = run(MemoryTree::new()
        .with("Dockerfile", worker)
        .with(".env.example", "PORT=7000\n"))
    .await;
    assert_eq!(sampled.port, Some(7000), "the control: its PORT");
    assert!(no_port(&sampled).is_empty(), "{:?}", sampled.findings);
    let plain = run(MemoryTree::new().with("index.html", "<h1>hi</h1>\n")).await;
    assert_eq!(plain.kind, Some(Kind::Static));
    assert_eq!(
        plain.port,
        Some(8080),
        "the control: the static server, with no Dockerfile"
    );
}

/// Spec 083 / H62: a stack's detection names its files for the deploy flow to read (the stack file,
/// the `.env` beside it when the listing has one, the sample file), off the wire; anything else
/// names none. The detection itself reads none of them but the sample file.
#[tokio::test]
async fn a_stack_names_its_files_off_the_wire() {
    let stack = detect("compose-stack", &Options::default()).await;
    assert_eq!(
        stack.stack_files,
        Some(StackFiles {
            compose: "compose.yaml".into(),
            dotenv: None,
            sample: Some(".env.example".into()),
        })
    );
    let wire = serde_json::to_value(&stack).unwrap();
    assert!(wire.get("stack_files").is_none(), "{wire}");
    assert_eq!(stack.read.files, 1, "the sample file only");
    // Under a directory, with a `.env`.
    let tree = MemoryTree::from_files([
        (
            "apps/shop/docker-compose.yml".to_owned(),
            b"services:\n  web:\n    image: x\n".to_vec(),
        ),
        ("apps/shop/.env".to_owned(), b"WEB_PORT=9000\n".to_vec()),
    ]);
    let options = Options {
        root: Some("apps/shop".into()),
        ..Options::default()
    };
    let nested = analyze(&tree, &builtin().unwrap(), &options).await.unwrap();
    assert_eq!(nested.kind, Some(Kind::Stack));
    assert_eq!(
        nested.stack_files,
        Some(StackFiles {
            compose: "apps/shop/docker-compose.yml".into(),
            dotenv: Some("apps/shop/.env".into()),
            sample: None,
        })
    );
    assert_eq!(nested.read.files, 0, "nothing of the stack is read here");
    assert_eq!(
        detect("express-api", &Options::default()).await.stack_files,
        None
    );
}
