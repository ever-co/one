//! `ever-one apps` as an operator runs it (spec 021, A21-6): the built binary, its exit codes
//! (0 done, 1 a problem, 2 an error) and what it prints.

#![cfg(feature = "plugin-apps")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::path::PathBuf;
use std::process::Command;

fn repo(path: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn ever_one(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ever-one"))
        .args(args)
        .output()
        .expect("run ever-one");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn validate_render_check_and_schema() {
    let manifest = repo("examples/apps/acme-shop.app.json");
    let manifest = manifest.to_str().unwrap();

    let (code, out, err) = ever_one(&["apps", "validate", manifest]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("ok (Acme Shop `acme-shop`"), "{out}");

    let bad = repo("crates/plugins/apps/fixtures/bad/unknown-field.app.json");
    let (code, _, err) = ever_one(&["apps", "validate", bad.to_str().unwrap()]);
    assert_eq!(code, 1, "a known-bad manifest fails");
    assert!(err.contains("/colour: unknown field `colour`"), "{err}");

    let fixture = repo("examples/apps/rendered/acme-shop");
    let (code, out, err) = ever_one(&[
        "apps",
        "render",
        manifest,
        "--gitops-repo",
        "https://git.example.com/acme/deploy.git",
        "--env",
        "all",
        "--out",
        fixture.to_str().unwrap(),
        "--check",
    ]);
    assert_eq!(code, 0, "the committed render is current: {err}");
    assert!(out.contains("match the render"), "{out}");

    let scratch = std::env::temp_dir().join(format!("ever-one-apps-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let (code, out, err) = ever_one(&[
        "apps",
        "render",
        manifest,
        "--gitops-repo",
        "https://git.example.com/acme/deploy.git",
        "--env",
        "dev",
        "--out",
        scratch.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("kustomization.yaml"), "{out}");
    assert!(
        scratch
            .join("apps/acme-shop-dev/kustomization.yaml")
            .is_file()
    );
    assert!(
        scratch
            .join("argocd/applications/acme-shop-dev.json")
            .is_file()
    );
    assert!(
        scratch
            .join("apps/databases/database-acme-shop-dev.json")
            .is_file()
    );
    assert!(
        !scratch.join("apps/acme-shop-stage").exists(),
        "only the env asked for"
    );
    assert!(
        !scratch.join("README.md").exists(),
        "nothing at the root of a checkout"
    );

    let (code, _, err) = ever_one(&[
        "apps",
        "render",
        manifest,
        "--gitops-repo",
        "https://git.example.com/acme/deploy.git",
        "--env",
        "qa",
        "--out",
        scratch.to_str().unwrap(),
    ]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("unknown environment `qa`"), "{err}");

    let _ = std::fs::remove_dir_all(&scratch);

    let (code, out, _) = ever_one(&["apps", "schema"]);
    assert_eq!(code, 0);
    let schema: serde_json::Value = serde_json::from_str(&out).expect("the schema is JSON");
    assert_eq!(schema["properties"]["schema_version"]["const"], 1);
}

/// Production is pinned by digest: refused without one, kept once it has one.
#[test]
fn production_needs_a_digest_once_and_keeps_it() {
    let manifest = repo("examples/apps/acme-shop.app.json");
    let manifest = manifest.to_str().unwrap();
    let scratch =
        std::env::temp_dir().join(format!("ever-one-apps-cli-prod-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let production = |digest: &[&str]| {
        let mut args = vec![
            "apps",
            "render",
            manifest,
            "--gitops-repo",
            "https://git.example.com/acme/deploy.git",
            "--env",
            "prod",
            "--out",
            scratch.to_str().unwrap(),
        ];
        args.extend(digest);
        ever_one(&args)
    };
    let (code, _, err) = production(&[]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("pinned by digest"), "{err}");
    assert!(
        !scratch.join("apps/acme-shop-prod").exists(),
        "nothing written"
    );
    let given = format!("server=sha256:{}", "d".repeat(64));
    for digest in [&["--digest", given.as_str()][..], &[]] {
        let (code, _, err) = production(digest);
        assert_eq!(code, 0, "{err}");
        let read = |path: &str| std::fs::read_to_string(scratch.join(path)).unwrap();
        assert!(read("apps/acme-shop-prod/deploy-server.json").contains(&given["server=".len()..]));
        assert!(!read("argocd/applications/acme-shop-prod.json").contains("argocd-image-updater"));
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
