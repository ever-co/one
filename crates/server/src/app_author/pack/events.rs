//! Read only declared JSON files under the App root. No resolvers or dependencies.
use super::{Budget, Path, Value, check_content, check_name, is_directory, read_file};
use crate::app_dev::worker::events::Definitions;
use anyhow::{Context as _, Result, ensure};

pub(super) fn read(budget: &mut Budget<'_>, root: &Path, spec: &Value) -> Result<Definitions> {
    let mut result = Definitions::default();
    let Some(block) = spec.get("events") else {
        return Ok(result);
    };
    let entries = block["emits"]
        .as_array()
        .context("event_source: declare emitted events")?;
    ensure!(
        block.as_object().is_some_and(|o| o.len() == 1) && (1..=32).contains(&entries.len()),
        "event_source: declare one to 32 outgoing events without listeners"
    );
    for event in entries {
        let name = event["name"]
            .as_str()
            .context("event_name: missing event name")?;
        let source = event["schema"]
            .as_str()
            .context("event_schema: each event needs a local JSON schema")?;
        let relative = source.strip_prefix("./").unwrap_or(source);
        ensure!(
            Path::new(relative)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                && relative.len() <= 256,
            "event_source: expected a relative JSON file"
        );
        let mut path = root.to_path_buf();
        let mut parts = relative.split('/').peekable();
        while let Some(part) = parts.next() {
            ensure!(!part.is_empty(), "event_source: empty path component");
            check_name(part)?;
            path.push(part);
            ensure!(
                is_directory(&path)? == parts.peek().is_some(),
                "event_source: invalid event file"
            );
        }
        let bytes = read_file(&path, budget.remaining.min(16 * 1024))?;
        budget.remaining -= bytes.len() as u64;
        check_content(&bytes, budget.key)?;
        result.insert(name, source, &bytes)?;
    }
    Ok(result)
}
