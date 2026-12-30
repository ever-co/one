//! Deterministic S4 tool descriptions. Building the list grants no access.
//! The publisher and verifier independently derive it from signed `OpenAPI`.
use anyhow::{Context as _, Result, bail, ensure};
use ever_app_package::write_sorted_json;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

fn canonical(v: &Value) -> Result<Vec<u8>> {
    write_sorted_json(v).context("tool_json: non-canonical schema")
}

fn label(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn safe_parameter(name: &str) -> bool {
    let n = name.to_ascii_lowercase().replace(['-', '_'], "");
    label(name)
        && !n.starts_with("xever")
        && ![
            "authorization",
            "cookie",
            "password",
            "secret",
            "apikey",
            "token",
            "credential",
            "signature",
        ]
        .iter()
        .any(|k| n.contains(k))
        && !matches!(
            n.as_str(),
            "host"
                | "origin"
                | "contentlength"
                | "forwarded"
                | "referer"
                | "connection"
                | "contenttype"
        )
}

// The file is the only resource. Depth, expanded nodes and scalar bytes
// bound reference chains, cycles and repeated use of the same schema.
fn expand(root: &Value, node: &Value, depth: u8, budget: &mut usize) -> Result<Value> {
    ensure!(depth <= 24, "tool_depth: reference or document too deep");
    let mut charge = |n: usize| -> Result<()> {
        *budget = budget
            .checked_sub(n)
            .context("tool_size: expanded document too large")?;
        Ok(())
    };
    charge(16)?;
    if let Some(fields) = node.as_object() {
        for key in fields.keys() {
            charge(key.len())?;
        }
        if let Some(reference) = fields.get("$ref") {
            let path = reference
                .as_str()
                .and_then(|s| s.strip_prefix('#'))
                .filter(|s| s.starts_with("/components/"))
                .context("tool_ref: only local components are allowed")?;
            ensure!(fields.len() == 1, "tool_ref: a reference must stand alone");
            let target = root.pointer(path).context("tool_ref: unknown component")?;
            return expand(root, target, depth + 1, budget);
        }
        let mut out = serde_json::Map::new();
        for (k, v) in fields {
            ensure!(!k.starts_with('$'), "tool_ref: unsupported schema keyword");
            out.insert(k.clone(), expand(root, v, depth + 1, budget)?);
        }
        Ok(Value::Object(out))
    } else if let Some(items) = node.as_array() {
        items
            .iter()
            .map(|item| expand(root, item, depth + 1, budget))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array)
    } else {
        if let Some(text) = node.as_str() {
            charge(text.len())?;
        }
        Ok(node.clone())
    }
}

fn depth_ok(value: &Value, depth: u8) -> bool {
    depth <= 12
        && match value {
            Value::Array(a) => a.iter().all(|v| depth_ok(v, depth + 1)),
            Value::Object(o) => o.values().all(|v| depth_ok(v, depth + 1)),
            _ => true,
        }
}

fn description(op: &Value) -> Result<String> {
    let text = op
        .get("description")
        .or_else(|| op.get("summary"))
        .and_then(Value::as_str)
        .context("tool_description: supply a description")?;
    let clean=text.chars().filter(|c|!c.is_control() && !matches!(c,'\u{ad}'|'\u{61c}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')).collect::<String>();
    ensure!(
        !clean.trim().is_empty() && clean.chars().count() <= 1024,
        "tool_description: use 1 to 1024 visible characters"
    );
    Ok(clean)
}

fn effect(method: &str, op: &Value) -> Result<&'static str> {
    let base = match method {
        "get" | "head" if op.get("requestBody").is_none() => 0,
        "delete" => 2,
        _ => 1,
    };
    let effects = ["read", "write", "destructive"];
    let index = match op.get("x-ever-effect") {
        Some(field) => effects
            .iter()
            .position(|v| field == *v)
            .context("tool_effect: unknown effect")?,
        None => base,
    };
    ensure!(
        index >= base,
        "tool_effect: cannot reduce the default effect"
    );
    Ok(effects[index])
}

fn content(value: &Value) -> Result<&Value> {
    let formats = value["content"]
        .as_object()
        .context("tool_content: expected JSON")?;
    ensure!(formats.len() == 1, "tool_content: only JSON is supported");
    formats
        .get("application/json")
        .and_then(|v| v.get("schema"))
        .filter(|v| v.is_object())
        .context("tool_content: expected JSON schema")
}

fn input(path: &str, op: &Value) -> Result<Value> {
    let mut props = BTreeMap::new();
    let mut required = Vec::new();
    let mut vars = path
        .split('/')
        .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    if let Some(parameters) = op.get("parameters") {
        for p in parameters
            .as_array()
            .context("tool_parameter: expected array")?
        {
            let name = p["name"]
                .as_str()
                .filter(|n| safe_parameter(n))
                .context("tool_parameter: invalid or reserved parameter name")?;
            ensure!(
                seen.insert(name.to_ascii_lowercase()),
                "tool_parameter: duplicate name"
            );
            let place = p["in"]
                .as_str()
                .context("tool_parameter: missing location")?;
            ensure!(
                matches!(place, "path" | "query" | "header"),
                "tool_parameter: unknown location"
            );
            let needed = p.get("required").is_some_and(|r| r == true);
            if place == "path" {
                ensure!(
                    needed && vars.remove(name),
                    "tool_parameter: invalid path parameter"
                );
            }
            let schema = p
                .get("schema")
                .filter(|v| v.is_object())
                .context("tool_parameter: expected a schema")?;
            props.insert(name, json!({"allOf":[schema],"x-ever-in":place}));
            if needed {
                required.push(name);
            }
        }
    }
    ensure!(vars.is_empty(), "tool_parameter: undeclared path parameter");
    if let Some(body) = op.get("requestBody") {
        ensure!(seen.insert("body".into()), "tool_parameter: ambiguous body");
        props.insert("body", content(body)?.clone());
        if body["required"] == true {
            required.push("body");
        }
    }
    required.sort_unstable();
    Ok(json!({"type":"object","properties":props,"required":required,"additionalProperties":false}))
}

fn operation(app: &str, method: &str, path: &str, op: &Value) -> Result<Value> {
    let id = op["operationId"]
        .as_str()
        .filter(|n| label(n))
        .context("tool_name: expected operationId")?;
    let name = format!("{app}__{id}");
    ensure!(name.len() <= 64, "tool_name: name exceeds 64 characters");
    ensure!(
        ["servers", "callbacks", "security"]
            .iter()
            .all(|k| op.get(k).is_none()),
        "tool_operation: external servers, credentials and callbacks are unavailable"
    );
    let input = input(path, op)?;
    let responses = op["responses"]
        .as_object()
        .context("tool_response: missing responses")?;
    let mut success = responses.iter().filter(|(k, _)| {
        k.len() == 3 && k.starts_with('2') && k.bytes().all(|c| c.is_ascii_digit())
    });
    let (_, response) = success
        .next()
        .context("tool_response: expected a success response")?;
    ensure!(
        success.next().is_none(),
        "tool_response: ambiguous success response"
    );
    let output = if response.get("content").is_some() {
        content(response)?.clone()
    } else {
        json!({"type":"null"})
    };
    for schema in [&input, &output] {
        ensure!(
            depth_ok(schema, 0) && canonical(schema)?.len() <= 65536,
            "tool_schema: schema exceeds limits"
        );
    }
    let mut tool = json!({"name":name,"description":description(op)?,"input":input,"output":output,
        "effect":effect(method,op)?,"method":method.to_ascii_uppercase(),"path":path});
    tool["hash"] = Value::String(super::hash(&canonical(&tool)?));
    Ok(tool)
}

fn route(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 1024
        && path[1..].split('/').all(|segment| {
            let param = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
            param.map_or_else(
                || {
                    !segment.is_empty()
                        && !matches!(segment, "." | "..")
                        && segment
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                },
                label,
            )
        })
}

/// Build a sorted tools part with its self-contained source from a checked
/// App name, S1 tools declaration and `OpenAPI` 3 document.
///
/// # Errors
/// Refuses unsupported transports, effects, references, parameters or schemas.
pub fn from_openapi(app: &str, spec: &Value, source: &Value) -> Result<Value> {
    ensure!(
        spec.get("openapi").and_then(Value::as_str).is_some()
            && spec.get("mcp").is_none()
            && spec.get("cli").is_none(),
        "tool_source: declare an OpenAPI file without other transports"
    );
    ensure!(source["openapi"].as_str().is_some_and(|s|matches!(s.strip_prefix("3.0.").or_else(||s.strip_prefix("3.1.")),Some(rest) if !rest.is_empty() && rest.bytes().all(|c|c.is_ascii_digit())))
        && source.get("servers").is_none() && source.get("security").is_none() && canonical(source)?.len()<=262_144,
        "tool_source: use an App-local OpenAPI 3.0 or 3.1 file up to 256 KiB");
    let mut include = BTreeSet::new();
    if let Some(items) = spec.get("include") {
        for item in items.as_array().context("tool_include: expected array")? {
            ensure!(
                include.insert(
                    item.as_str()
                        .context("tool_include: expected operationId")?
                ),
                "tool_include: duplicate operation"
            );
        }
        ensure!(!include.is_empty(), "tool_include: empty selection");
    }
    let mut found = BTreeSet::new();
    let mut tools = BTreeMap::new();
    let paths = expand(source, &source["paths"], 0, &mut 2_097_152)?;
    for (path, item) in paths.as_object().context("tool_path: missing paths")? {
        ensure!(route(path), "tool_path: invalid App path");
        for (method, op) in item.as_object().context("tool_path: invalid path item")? {
            if matches!(method.as_str(), "description" | "summary") {
                continue;
            }
            ensure!(
                matches!(
                    method.as_str(),
                    "get" | "head" | "delete" | "post" | "put" | "patch"
                ),
                "tool_method: unsupported method or path option"
            );
            let id = op["operationId"]
                .as_str()
                .context("tool_name: missing operationId")?;
            ensure!(
                found.insert(id.to_ascii_lowercase()),
                "tool_name: duplicate operationId"
            );
            if include.is_empty() || include.contains(id) {
                ensure!(tools.len() < 200, "tool_count: more than 200 tools");
                tools.insert(id, operation(app, method, path, op)?);
            }
        }
    }
    ensure!(
        !tools.is_empty() && (include.is_empty() || tools.len() == include.len()),
        "tool_include: missing operation"
    );
    Ok(json!({"schema":1,"openapi":source,"tools":tools.into_values().collect::<Vec<_>>()}))
}

pub(super) fn check(app: &str, spec: &Value, part: Option<&Value>) -> Result<Vec<Value>> {
    match (spec.get("tools"), part) {
        (None, None) => Ok(Vec::new()),
        (Some(block), Some(part)) => {
            let built = from_openapi(app, block, &part["openapi"])?;
            ensure!(built == *part, "tool_mismatch: tool definitions changed");
            Ok(built["tools"]
                .as_array()
                .context("missing tools")?
                .iter()
                .map(|t| json!({"name":t["name"],"effect":t["effect"],"hash":t["hash"]}))
                .collect())
        }
        _ => bail!("tool_mismatch: expected exactly the declared tool definitions"),
    }
}
