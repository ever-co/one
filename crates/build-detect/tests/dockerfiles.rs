//! The generator's golden corpus (spec 032 / H11 decision 8, A-H11-7): every fixture repository
//! the detector builds from a plan gives a Dockerfile byte for byte equal to
//! `fixtures/dockerfiles/<name>.Dockerfile`. The corpus is H62's repositories
//! (`crates/plugins/deploy-flow/fixtures/repos/`, those that build from a plan) and H11's own
//! (`fixtures/repos/`, every one of which must give a Dockerfile): at least
//! [`CORPUS_MIN`] Dockerfiles. `UPDATE_GOLDEN=1 cargo test -p ever-one-build-detect` rewrites the
//! expected files; review the diff before committing it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point"
)]

use std::path::{Path, PathBuf};

use ever_one_build_detect::generate;
use ever_one_build_detect::{Builder, MemoryTree, Options, analyze, builtin};

/// The fewest Dockerfiles the corpus pins (A-H11-7).
const CORPUS_MIN: usize = 80;

fn h62_repos() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugins/deploy-flow/fixtures/repos")
}

fn h11_repos() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/repos")
}

fn expected() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/dockerfiles")
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The Dockerfile of a fixture repository, or why there is none.
async fn generated(dir: &Path) -> Result<String, String> {
    let tree = MemoryTree::from_dir(dir).unwrap();
    let analysis = analyze(&tree, &builtin().unwrap(), &Options::default())
        .await
        .unwrap();
    if !matches!(analysis.builder, Some(Builder::Detect | Builder::Static)) {
        return Err(format!("builder {:?}", analysis.builder));
    }
    generate::for_analysis(&analysis, &builtin().unwrap())
        .map_err(|e| format!("{e} ({:?})", analysis.plan))
}

#[tokio::test]
async fn every_detected_plan_gives_its_golden_dockerfile() {
    let update = std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1");
    let mut corpus: Vec<(String, Result<String, String>, bool)> = Vec::new();
    for name in names(&h62_repos()) {
        let text = generated(&h62_repos().join(&name)).await;
        corpus.push((name, text, false));
    }
    for name in names(&h11_repos()) {
        let text = generated(&h11_repos().join(&name)).await;
        corpus.push((name, text, true));
    }
    let missing: Vec<String> = corpus
        .iter()
        .filter(|(_, text, own)| *own && text.is_err())
        .map(|(name, text, _)| format!("{name}: {}", text.as_ref().unwrap_err()))
        .collect();
    assert!(
        missing.is_empty(),
        "H11 fixtures without a Dockerfile:\n{}",
        missing.join("\n")
    );
    let mut pinned = 0;
    for (name, text, _) in &corpus {
        let Ok(text) = text else { continue };
        let path = expected().join(format!("{name}.Dockerfile"));
        if update {
            std::fs::create_dir_all(expected()).unwrap();
            std::fs::write(&path, text).unwrap();
        } else {
            let want = std::fs::read_to_string(&path)
                .unwrap_or_else(|_| panic!("{name}: no golden file (run with UPDATE_GOLDEN=1)"))
                .replace("\r\n", "\n");
            assert_eq!(text, &want, "{name}: the generated Dockerfile changed");
        }
        pinned += 1;
    }
    assert!(
        pinned >= CORPUS_MIN,
        "{pinned} Dockerfiles; the corpus needs {CORPUS_MIN}"
    );
    // Every language the generator writes is in the corpus.
    for language in [
        "node", "python", "go", "rust", "ruby", "php", "elixir", "deno",
    ] {
        assert!(
            corpus.iter().any(|(_, text, _)| text
                .as_ref()
                .is_ok_and(|t| t.contains(&format!("detected build plan ({language}")))),
            "no {language} fixture gave a Dockerfile"
        );
    }
}
