//! The store's copies on a node (spec 088 decision 19): once a day the file is copied with the engine's own
//! online copy into a folder of the platform's state (H15), as `gateway-<milliseconds>.db`, and the oldest go
//! when more than [`super::Limits::copies_kept`] are there. A copy is written under another name first and
//! takes its own only when it is whole, so a copy that is there is one that a start can open. A copy cut
//! off (a restart, no memory left) leaves its part behind: each copy first removes the parts there that
//! nobody has written for [`PART_KEPT`]. During a switch two generations share the folder, so a part that
//! is newer may be the other one's copy under way, and it stays.

use std::path::{Path, PathBuf};

use ever_one_app_gateway_core::Millis;

use crate::shell::Shell;

const PREFIX: &str = "gateway-";
const SUFFIX: &str = ".db";
const PART: &str = ".part";
/// The engine's journal of a part being written.
const PART_JOURNAL: &str = ".part-journal";
/// How long a part nobody writes stays: far longer than a copy takes.
pub(crate) const PART_KEPT: std::time::Duration = std::time::Duration::from_secs(3600);

/// Makes a copy when the newest one is older than `every`, then keeps the `kept` newest. Says where the new
/// one is, or nothing when none was due.
///
/// # Errors
/// What went wrong, without a value of the store.
pub(crate) async fn when_due(
    shell: &Shell,
    folder: &Path,
    now: Millis,
    every: std::time::Duration,
    kept: usize,
) -> Result<Option<PathBuf>, String> {
    let mut made = taken(folder).await?;
    let every = Millis::try_from(every.as_millis()).unwrap_or(Millis::MAX);
    if made
        .last()
        .is_some_and(|newest| now.saturating_sub(*newest) < every)
    {
        return Ok(None);
    }
    let name = format!("{PREFIX}{now:015}{SUFFIX}");
    let part = folder.join(format!("{name}{PART}"));
    sweep(folder).await?;
    shell
        .copy(&part)
        .await
        .map_err(|error| format!("the copy: {error}"))?;
    let whole = folder.join(&name);
    tokio::fs::rename(&part, &whole)
        .await
        .map_err(|error| format!("the copy's name: {}", error.kind()))?;
    made.push(now);
    made.sort_unstable();
    made.dedup();
    let old = made.len().saturating_sub(kept);
    for at in made.iter().take(old) {
        let path = folder.join(format!("{PREFIX}{at:015}{SUFFIX}"));
        if let Err(error) = tokio::fs::remove_file(&path).await {
            tracing::warn!(error = %error.kind(), path = %path.display(), "an old copy stays");
        }
    }
    Ok(Some(whole))
}

/// Removes the parts of copies that were cut off, with their journals, each as big as the store; the
/// prune counts only whole copies. A part written within [`PART_KEPT`] stays: it may be another
/// generation's copy under way. Other files are not touched.
async fn sweep(folder: &Path) -> Result<(), String> {
    let mut entries = tokio::fs::read_dir(folder)
        .await
        .map_err(|error| format!("the folder of copies: {}", error.kind()))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| format!("the folder of copies: {}", error.kind()))?
    {
        let name = entry.file_name();
        let cut_off = name
            .to_str()
            .is_some_and(|name| name.ends_with(PART) || name.ends_with(PART_JOURNAL));
        let written = entry
            .metadata()
            .await
            .ok()
            .and_then(|meta| meta.modified().ok());
        let old = written
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= PART_KEPT);
        if cut_off && old {
            let path = entry.path();
            if let Err(error) = tokio::fs::remove_file(&path).await {
                tracing::warn!(error = %error.kind(), path = %path.display(), "a cut-off copy stays");
            }
        }
    }
    Ok(())
}

/// The times of the copies in the folder, the oldest first. Other files are not looked at.
async fn taken(folder: &Path) -> Result<Vec<Millis>, String> {
    let mut entries = tokio::fs::read_dir(folder)
        .await
        .map_err(|error| format!("the folder of copies: {}", error.kind()))?;
    let mut made = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| format!("the folder of copies: {}", error.kind()))?
    {
        let name = entry.file_name();
        let at = name
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX))
            .and_then(|rest| rest.strip_suffix(SUFFIX))
            .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<Millis>().ok());
        if let Some(at) = at {
            made.push(at);
        }
    }
    made.sort_unstable();
    Ok(made)
}
