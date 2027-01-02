//! The source block of a resource spec (spec 029 / H08 decision 2): where a resource's code or
//! image comes from. Its schema, `schema/source.schema.json`, is the one text every kind that
//! builds (`app` now; `static` and `stack` when specs H11 and H05 register them) takes as its
//! `source` field: a kind registered [`crate::KindRegistration::with_source`] gets the field and
//! the schema's definitions merged into its own schema when it registers, so the validator (whose
//! references are local) checks it like any other field.
//!
//! The schema checks shape only. What needs the platform's state (that a connection belongs to
//! the resource's workspace, that a ref is well formed) is checked by the `sources` plugin through
//! the [`crate::slots::SpecChecks`] slot when a resource is created or changed.

use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::schema::{Problem, Schema};

/// The schema's text.
pub const SOURCE_SCHEMA: &str = include_str!("../schema/source.schema.json");

/// The field a kind's spec holds the source block in.
pub const FIELD: &str = "source";

/// Adds the `source` field (and the schema's definitions) to a kind's schema.
///
/// # Errors
/// A kind schema that is not an object, already declares `source`, or defines one of the
/// source schema's `$defs` names itself.
pub fn compose(kind_schema: &mut Value) -> Result<(), String> {
    compose_block(
        kind_schema,
        SOURCE_SCHEMA,
        FIELD,
        "Where the resource's code or image comes from (spec H08).",
        "#/$defs/source",
    )
}

/// Adds the field `field` (a `$ref` to `reference`) and the `$defs` of the block schema `text` to
/// a kind's schema: the one way a shared block (`source`, `deploy`) joins a kind.
pub(crate) fn compose_block(
    kind_schema: &mut Value,
    text: &str,
    field: &str,
    description: &str,
    reference: &str,
) -> Result<(), String> {
    let block: Value = serde_json::from_str(text).map_err(|e| format!("{field} schema: {e}"))?;
    let root = kind_schema
        .as_object_mut()
        .ok_or("a kind schema with a source is an object")?;
    let properties = root
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("`properties` is an object")?;
    if properties.contains_key(field) {
        return Err(format!("the kind declares `{field}` itself"));
    }
    properties.insert(
        field.into(),
        serde_json::json!({ "description": description, "$ref": reference }),
    );
    let defs = root
        .entry("$defs")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("`$defs` is an object")?;
    for (name, def) in block
        .get("$defs")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if defs.insert(name.clone(), def.clone()).is_some() {
            return Err(format!(
                "the kind defines `$defs/{name}`, which the {field} schema owns"
            ));
        }
    }
    Ok(())
}

fn compiled() -> Option<&'static Schema> {
    static SCHEMA: OnceLock<Option<Schema>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            serde_json::from_str(SOURCE_SCHEMA)
                .ok()
                .and_then(|root| Schema::compile(root).ok())
        })
        .as_ref()
}

/// Every problem a source block has on its own (empty when it is valid).
#[must_use]
pub fn validate(block: &Value) -> Vec<Problem> {
    match compiled() {
        Some(schema) => schema.validate(block),
        None => vec![Problem::new("", "the source schema does not compile")],
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{SOURCE_SCHEMA, compose, validate};
    use crate::schema::Schema;

    const CONNECTION: &str = "con_01J9W6ZZZZZZZZZZZZZZZZZZZZ";

    fn problems(block: &Value) -> Vec<String> {
        validate(block).iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_schema_compiles() {
        let root: Value = serde_json::from_str(SOURCE_SCHEMA).unwrap();
        Schema::compile(root).unwrap();
    }

    /// Every kind of source in its valid shapes.
    #[test]
    fn valid_shapes_pass() {
        for block in [
            json!({ "kind": "git", "connection": CONNECTION, "repo": "acme/shop", "ref": { "branch": "main" } }),
            json!({ "kind": "git", "connection": CONNECTION, "repo": "group/sub/app", "ref": { "tag": "v*" },
                    "root_dir": "apps/web", "watch_paths": ["apps/web/**", "packages/ui/**", "!**/*.md"],
                    "skip_markers": false, "auto": "tag",
                    "clone": { "depth": 0, "submodules": "recursive", "lfs": true, "keep_git_dir": true },
                    "overlays": [{ "path": "config/app.toml", "op": "replace", "content": "x = 1" },
                                 { "path": "docs", "op": "delete" }],
                    "poll_interval_minutes": 5 }),
            json!({ "kind": "git", "connection": CONNECTION, "repo": "acme/shop",
                    "ref": { "commit": "0123456789abcdef0123456789abcdef01234567" } }),
            json!({ "kind": "image", "repository": "docker.io/grafana/grafana", "track": { "mode": "semver", "value": "^11.2" } }),
            json!({ "kind": "image", "repository": "ghcr.io/acme/api", "tag": "stable", "registry": "reg_01J9W6ZZZZZZZZZZZZZZZZZZZZ" }),
            json!({ "kind": "image", "repository": "ghcr.io/acme/api", "digest": format!("sha256:{}", "a".repeat(64)) }),
            json!({ "kind": "upload", "upload_id": "upl_01J9W6ZZZZZZZZZZZZZZZZZZZZ" }),
            json!({ "kind": "inline", "dockerfile": "FROM busybox\n", "files": [{ "path": "index.html", "content": "hi" }] }),
            json!({ "kind": "inline", "compose": "services: {}\n" }),
            json!({ "kind": "none" }),
        ] {
            assert_eq!(problems(&block), Vec::<String>::new(), "{block}");
        }
    }

    /// Refused shapes, each with the problem a person can act on.
    #[test]
    fn refused_shapes_say_why() {
        let cases = [
            (json!({ "kind": "svn" }), "/kind: must be one of"),
            (
                json!({ "kind": "git", "connection": "con_x", "repo": "a/b", "ref": { "branch": "main" } }),
                "/connection",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "noslash", "ref": { "branch": "main" } }),
                "/repo",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "a/b", "ref": {} }),
                "/ref: must have at least 1 entries",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "a/b", "ref": { "branch": "m", "tag": "v" } }),
                "/ref: must have at most 1 entries",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "a/b", "ref": { "commit": "abc" } }),
                "/ref/commit",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "a/b", "ref": { "branch": "m" }, "root_dir": "/etc" }),
                "/root_dir",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "a/b", "ref": { "branch": "m" }, "token": "x" }),
                "unknown field `token`",
            ),
            (
                json!({ "kind": "git", "connection": CONNECTION, "repo": "a/b", "ref": { "branch": "m" }, "clone": { "depth": -1 } }),
                "/clone/depth",
            ),
            (
                json!({ "kind": "image", "repository": "ghcr.io/a/b" }),
                "needs exactly one of `tag`, `digest`, `track`",
            ),
            (
                json!({ "kind": "image", "repository": "ghcr.io/a/b", "tag": "x", "digest": format!("sha256:{}", "a".repeat(64)) }),
                "needs exactly one of",
            ),
            (
                json!({ "kind": "image", "repository": "ghcr.io/a/b", "track": { "mode": "newest", "value": "x" } }),
                "/track/mode",
            ),
            (
                json!({ "kind": "inline" }),
                "needs exactly one of `dockerfile`, `compose`",
            ),
            (
                json!({ "kind": "inline", "dockerfile": "x".repeat(65_537) }),
                "/dockerfile: must be at most 65536 characters",
            ),
            (
                json!({ "kind": "upload", "upload_id": "upl_nope" }),
                "/upload_id",
            ),
            (
                json!({ "kind": "none", "image": "x" }),
                "unknown field `image`",
            ),
            (json!("git"), "expected"),
        ];
        for (block, want) in cases {
            let got = problems(&block);
            assert!(
                got.iter().any(|p| p.contains(want)),
                "{block}: want {want:?} in {got:?}"
            );
        }
    }

    #[test]
    fn a_kind_schema_gains_the_field() {
        let mut kind = json!({ "type": "object", "additionalProperties": false,
                               "properties": { "image": { "type": "string" } } });
        compose(&mut kind).unwrap();
        let schema = Schema::compile(kind.clone()).unwrap();
        assert_eq!(
            schema.validate(&json!({ "image": "x", "source": { "kind": "none" } })),
            [] as [crate::schema::Problem; 0]
        );
        let bad = schema.validate(&json!({ "source": { "kind": "git" } }));
        assert!(
            bad.iter().any(|p| p.pointer.starts_with("/source")),
            "{bad:?}"
        );
        // A kind that owns the name already is refused.
        assert!(
            compose(&mut kind)
                .unwrap_err()
                .contains("declares `source`")
        );
        let mut clash = json!({ "$defs": { "sourceGit": {} } });
        assert!(compose(&mut clash).unwrap_err().contains("$defs/sourceGit"));
    }
}
