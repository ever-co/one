//! Read a local `OpenAPI` file with the same YAML safety rules as other
//! authoring inputs. Never consult a URL, import resolver or generator.
use super::{Budget, Path, Value, check_content, check_name, read_file};
use anyhow::{Context as _, Result, bail, ensure};
use ever_one_yaml::Yaml;

fn value(node: Yaml, depth: u8) -> Result<Value> {
    ensure!(depth <= 24, "tool_depth: OpenAPI file is too deeply nested");
    Ok(match node {
        Yaml::Hash(fields) => {
            let mut out = serde_json::Map::new();
            for (key, child) in fields {
                let key = match key {
                    Yaml::String(s) => s,
                    Yaml::Integer(n) if (100..=599).contains(&n) => n.to_string(),
                    _ => bail!("tool_json: expected text keys"),
                };
                ensure!(
                    out.insert(key, value(child, depth + 1)?).is_none(),
                    "tool_json: duplicate key"
                );
            }
            Value::Object(out)
        }
        Yaml::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|n| value(n, depth + 1))
                .collect::<Result<Vec<_>>>()?,
        ),
        Yaml::Boolean(b) => Value::Bool(b),
        Yaml::Null => Value::Null,
        Yaml::String(s) => Value::String(s),
        Yaml::Integer(n) => Value::Number(n.into()),
        _ => bail!("tool_json: use JSON values with integer numbers"),
    })
}

pub(super) fn read(budget: &mut Budget<'_>, root: &Path, doc: &Value) -> Result<Option<Value>> {
    let Some(block) = doc["spec"].get("tools") else {
        return Ok(None);
    };
    let path = block["openapi"]
        .as_str()
        .context("tool_source: declare an OpenAPI file")?;
    let file = path.strip_prefix("./").unwrap_or(path);
    check_name(file)?;
    ensure!(
        !file.contains('/') && matches!(file.rsplit_once('.'), Some((_, "yml" | "yaml" | "json"))),
        "tool_source: use a YAML or JSON file at the App root"
    );
    let bytes = read_file(&root.join(file), budget.remaining.min(262_144))?;
    budget.remaining -= bytes.len() as u64;
    check_content(&bytes, budget.key)?;
    let raw = std::str::from_utf8(&bytes).context("tool_source: expected UTF-8")?;
    let yaml = ever_one_yaml::load(raw)
        .ok()
        .flatten()
        .context("tool_source: invalid or ambiguous OpenAPI file")?;
    let source = value(yaml, 0)?;
    let name = doc["name"].as_str().context("missing App name")?;
    ever_one_app_release::tools::from_openapi(name, block, &source).map(Some)
}
