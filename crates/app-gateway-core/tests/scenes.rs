//! Every scene, its own checks, and the record of what happened in it.
#![allow(clippy::unwrap_used, reason = "this is a test")]

mod world;

use std::fmt::Write as _;
use std::path::Path;

use world::scenes::SCENES;
use world::{World, session_hash};

/// `fixtures/traces` holds what happened in each scene: one line per event, need, answer and decision. A
/// change there is a change of behaviour that a reviewer should see. `UPDATE_TRACES=1` writes it anew.
#[test]
fn every_scene_holds_and_is_the_one_on_record() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/traces");
    let update = std::env::var_os("UPDATE_TRACES").is_some();
    let mut differ = String::new();
    for (name, scene) in SCENES {
        let mut w = World::new();
        scene(&mut w);
        // Decision 3 allows 8 rounds and wants no scene to need more than 6.
        assert!(w.most_rounds <= 6, "{name}: {} rounds", w.most_rounds);
        let file = folder.join(format!("{name}.jsonl"));
        if update {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(&file, w.record()).unwrap();
            continue;
        }
        let wanted = std::fs::read_to_string(&file)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        let record = w.record();
        let lines = wanted.lines().map(Some).chain(std::iter::repeat(None));
        let first = record
            .lines()
            .zip(lines)
            .enumerate()
            .find(|(_, (is, was))| Some(*is) != *was);
        if let Some((at, (is, was))) = first {
            let line = at + 1;
            writeln!(
                differ,
                "{name}, line {line}:\n  was {}\n  is  {is}",
                was.unwrap_or("nothing")
            )
            .unwrap();
        } else if record != wanted {
            writeln!(differ, "{name}: the record goes on").unwrap();
        }
    }
    assert!(
        differ.is_empty(),
        "{differ}\nIf this is meant: UPDATE_TRACES=1 and read the difference."
    );
}

/// No record holds a secret that a browser sends: the store's side of a trace shows hashes only.
#[test]
fn the_store_never_learns_a_secret() {
    let mut w = World::new();
    world::scenes::SCENES
        .iter()
        .find(|(name, _)| *name == "sessions-one-sign-in-two-apps")
        .unwrap()
        .1(&mut w);
    let record = w.record();
    let asked: Vec<&str> = record
        .lines()
        .filter(|line| line.starts_with(r#"{"needs""#))
        .collect();
    let secrets: Vec<&String> = w.jar.values().collect();
    assert_ne!(asked, [] as [&str; 0]);
    for secret in secrets {
        assert!(
            asked.iter().all(|line| !line.contains(secret.as_str())),
            "{secret}"
        );
    }
    assert!(
        asked
            .iter()
            .any(|line| line.contains(&session_hash("home-per_ada").to_string()))
    );
}
