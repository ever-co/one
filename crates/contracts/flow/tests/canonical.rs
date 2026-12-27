//! The canonical fixtures (`fixtures/canonical/`): each `<name>.json` reads to exactly the bytes of
//! `<name>.canonical.json`, whose hash is `hashes.json`'s `<name>`. The console's TypeScript
//! canonicaliser is checked against the same files (spec 082), so both write the same bytes.
//!
//! `EVER_FLOW_BLESS=1` rewrites the expected files from the Rust canonicaliser (review the diff).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test: a failed assertion is the failure"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use ever_one_flow_api::doc;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/canonical")
}

fn inputs() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(dir())
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            let stem = name.strip_suffix(".json")?;
            if stem.ends_with(".canonical") || stem == "hashes" {
                return None;
            }
            Some((
                stem.to_owned(),
                std::fs::read_to_string(dir().join(&name)).unwrap(),
            ))
        })
        .collect();
    out.sort();
    out
}

#[test]
fn every_fixture_reads_to_its_canonical_bytes_and_hash() {
    let bless = std::env::var_os("EVER_FLOW_BLESS").is_some();
    let fixtures = inputs();
    assert!(fixtures.len() >= 5, "the fixture set is there");
    let mut hashes = BTreeMap::new();
    for (name, text) in &fixtures {
        let document = doc::parse(text).unwrap_or_else(|p| panic!("{name}: {p:#?}"));
        let canonical = document.canonical();
        let hash = document.hash();
        hashes.insert(name.clone(), hash.clone());
        let expected_path = dir().join(format!("{name}.canonical.json"));
        if bless {
            std::fs::write(&expected_path, &canonical).unwrap();
        }
        let expected = std::fs::read(&expected_path).unwrap_or_default();
        assert_eq!(
            String::from_utf8_lossy(&canonical),
            String::from_utf8_lossy(&expected),
            "{name}: the canonical bytes changed (EVER_FLOW_BLESS=1 rewrites them)"
        );
        // Reading the canonical bytes gives them back unchanged.
        let again = doc::parse(std::str::from_utf8(&canonical).unwrap()).unwrap();
        assert_eq!(again.canonical(), canonical, "{name}: not a fixed point");
        assert_eq!(doc::hash_bytes(&canonical), hash);
    }
    let hashes_path = dir().join("hashes.json");
    if bless {
        let text = format!("{}\n", serde_json::to_string_pretty(&hashes).unwrap());
        std::fs::write(&hashes_path, text).unwrap();
    }
    let committed: BTreeMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(&hashes_path).unwrap_or_default())
            .unwrap_or_default();
    assert_eq!(
        committed, hashes,
        "hashes.json is stale (EVER_FLOW_BLESS=1)"
    );
}

#[test]
fn a_changed_value_changes_the_canonical_bytes_and_the_hash() {
    let (_, text) = inputs()
        .into_iter()
        .find(|(n, _)| n == "deploy-on-push")
        .unwrap();
    let a = doc::parse(&text).unwrap();
    let b = doc::parse(&text.replace("\"x\": 480", "\"x\": 481")).unwrap();
    assert_ne!(a.canonical(), b.canonical());
    assert_ne!(a.hash(), b.hash());
}
