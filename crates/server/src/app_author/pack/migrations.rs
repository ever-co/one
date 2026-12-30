//! Keep the package and local worker on the same ordered migration snapshot.
use super::{Budget, Files, Path, Value};
use anyhow::{Context as _, ensure};

type Schemas = std::collections::BTreeMap<String, Vec<(String, String)>>;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn check(steps: &[(String, String)]) -> anyhow::Result<()> {
    ever_one_local_needs::Database::check(steps).map_err(anyhow::Error::msg)
}
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn check(_steps: &[(String, String)]) -> anyhow::Result<()> {
    anyhow::bail!("SQLite schema checks require the Linux x86-64 worker profile")
}

pub(super) fn read(
    budget: &mut Budget<'_>,
    root: &Path,
    spec: &Value,
    validate: bool,
) -> anyhow::Result<Schemas> {
    let mut schemas = Schemas::new();
    for need in spec["needs"].as_array().into_iter().flatten() {
        let Some(migration) = need.get("migrations") else {
            continue;
        };
        ensure!(
            need["type"] == "sql"
                && need["engines"]
                    .as_array()
                    .is_some_and(|engines| engines.iter().any(|e| e == "sqlite" || e == "any"))
                && migration
                    .as_object()
                    .is_some_and(|object| object.len() == 1 && object.contains_key("dir")),
            "local workers only support an additive SQL migrations directory"
        );
        let name = need["name"].as_str().context("missing SQL need name")?;
        let mut files = budget.folder(root, &migration["dir"])?;
        ensure!(
            files.len() <= 128,
            "use at most 128 local migrations per database"
        );
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut steps = Vec::new();
        for (file, bytes) in files {
            ensure!(
                file.is_ascii()
                    && Path::new(&file)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
                    && !file.contains('/')
                    && bytes.len() <= 65536,
                "use flat ASCII .sql files of at most 64 KiB"
            );
            let sql = String::from_utf8(bytes).context("expected UTF-8 migration")?;
            steps.push((file, sql));
        }
        if validate {
            check(&steps)?;
        }
        ensure!(
            schemas.insert(name.to_owned(), steps).is_none(),
            "duplicate SQL need"
        );
    }
    Ok(schemas)
}

pub(super) fn package(budget: &mut Budget<'_>, root: &Path, spec: &Value) -> anyhow::Result<Files> {
    let mut result = Vec::new();
    for (name, steps) in read(budget, root, spec, true)? {
        for (file, sql) in steps {
            result.push((format!("{name}/{file}"), sql.into_bytes()));
        }
    }
    Ok(result)
}
