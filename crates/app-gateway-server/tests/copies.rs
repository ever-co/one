//! The store's daily copy (spec 088 decision 19): a copy is made at the first minute and then once each
//! `copy_every`, written whole under its own name, the oldest go beyond `copies_kept`, and a copy opens as the
//! store it was, with what was in it then. Here a day is a second.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::case_sensitive_file_extension_comparisons,
    reason = "this is a test, and the names are the program's own"
)]

mod running;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ever_one_app_gateway_core::{Answered, Millis, StoreOp};
use running::{App, Gateway, signed_in};

use ever_one_app_gateway_server::serve::{Limits, Listen};
use ever_one_app_gateway_server::store::Store;

/// Five times the slowest wait seen for a copy to appear.
const MOMENT: Duration = Duration::from_secs(10);

fn copies(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .expect("the folder")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// The names in `folder` without a copy that is still being written (`.part`, and its journal).
fn finished(folder: &Path) -> Vec<String> {
    copies(folder)
        .into_iter()
        .filter(|name| !name.contains(".part"))
        .collect()
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < MOMENT, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn the_store_is_copied_each_day_and_a_week_is_kept() {
    let folder: PathBuf = std::env::temp_dir().join(format!(
        "ever-gateway-copies-{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ));
    std::fs::create_dir_all(&folder).expect("a folder");
    std::fs::write(folder.join("notes.txt"), "not a copy").expect("another file");
    // An old day's copy, cut off while it was written: its part and the engine's journal stayed.
    let cut_off = [
        "gateway-001797580800000.db.part",
        "gateway-001797580800000.db.part-journal",
    ];
    let long_ago = std::time::SystemTime::now() - Duration::from_hours(2);
    for name in cut_off {
        let path = folder.join(name);
        std::fs::write(&path, "half a copy").expect("a part");
        let file = std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("the part");
        file.set_modified(long_ago).expect("its time");
    }
    // Another generation's copy under way (two share the folder during a switch): it stays.
    let under_way = "gateway-001797580900000.db.part";
    std::fs::write(folder.join(under_way), "a copy under way").expect("a part");
    let limits = Limits {
        timer: Duration::from_millis(100),
        copy_every: Duration::from_secs(1),
        copies_kept: 2,
        ..Limits::default()
    };
    let app = App::start().await;
    let any = Listen::Port("127.0.0.1:0".parse().expect("an address"));
    let gateway = Gateway::start_with(app.port, limits, any, Some(folder.clone())).await;
    let session = signed_in(&gateway.store, "ses_ben").await;

    // A copy under way shows as `.part` first: wait for one that is whole.
    until("a first copy", || {
        copies(&folder).iter().any(|name| name.ends_with(".db"))
    })
    .await;
    let first = finished(&folder);
    let now = copies(&folder);
    assert!(
        cut_off
            .iter()
            .all(|name| !now.contains(&(*name).to_owned())),
        "the cut-off copy went before the next: {now:?}"
    );
    assert!(
        now.contains(&under_way.to_owned()),
        "a part written just now stays: {now:?}"
    );
    assert!(
        first[0].starts_with("gateway-") && first[0].ends_with(".db"),
        "{first:?}"
    );
    // Three days later two copies are there, the newest ones, and the other file was not touched;
    // read between two copies (one under way, or one whole before the oldest went, is a moment).
    tokio::time::sleep(Duration::from_millis(3_300)).await;
    until("two copies, the newest", || {
        let now = finished(&folder);
        now.len() == 3 && !now.contains(&first[0])
    })
    .await;
    let later = finished(&folder);
    assert_eq!(later.len(), 3, "two copies and the other file: {later:?}");
    assert!(later.contains(&"notes.txt".to_owned()));
    assert!(
        !later.contains(&first[0]),
        "the oldest went: {first:?} {later:?}"
    );
    let newest = later
        .iter()
        .filter(|name| name.ends_with(".db"))
        .max()
        .expect("a copy");
    let at: Millis = newest
        .trim_start_matches("gateway-")
        .trim_end_matches(".db")
        .parse()
        .expect("a time");
    assert!(at > 0);

    // The copy is a store, with the session that was made before it.
    let copy = Store::file(&folder.join(newest))
        .await
        .expect("the copy opens");
    let hash = running::session_hash(&session);
    let found = copy.step(&StoreOp::SessionGet { hash }, &[]).await;
    assert!(matches!(found, Answered::Session(Some(_))), "{found:?}");
    copy.close().await;
    drop(gateway);
}
