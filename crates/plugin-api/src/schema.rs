//! Validates an action's input against the JSON Schema it declares (rule R13: tool arguments are
//! schema-validated), before the action runs, on every surface.
//!
//! The subset the action schemas use: `type` (one or a list), `properties`, `required`,
//! `additionalProperties` (`false` or a schema), `items`, `enum`, `const`, `minLength`,
//! `maxLength`, `minimum`, `maximum`, `minItems`, `maxItems`, and `format: email` / `uri` (light
//! checks). Other keywords (`default`, `description`, `title`, `examples`) are annotations and
//! are ignored, as JSON Schema says.

use serde_json::Value;

/// The first way `value` breaks `schema`, as a path and a reason (`/email: must be a string`).
///
/// # Errors
/// What did not hold.
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    check(schema, value, "")
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_type(v: &Value, ty: &str) -> bool {
    match ty {
        "number" => v.is_number(),
        "integer" => type_name(v) == "integer" || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        other => type_name(v) == other,
    }
}

fn at(path: &str) -> &str {
    if path.is_empty() { "input" } else { path }
}

#[allow(
    clippy::too_many_lines,
    reason = "one keyword per block, in the order the spec lists them"
)]
fn check(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(s) = schema.as_object() else {
        // `true` / `{}` accept everything; `false` accepts nothing.
        return if schema == &Value::Bool(false) {
            Err(format!("{}: is not allowed", at(path)))
        } else {
            Ok(())
        };
    };
    if let Some(ty) = s.get("type") {
        let allowed: Vec<&str> = match ty {
            Value::String(t) => vec![t.as_str()],
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !allowed.is_empty() && !allowed.iter().any(|t| is_type(value, t)) {
            return Err(format!(
                "{}: must be {} (got {})",
                at(path),
                allowed.join(" or "),
                type_name(value)
            ));
        }
    }
    if let Some(options) = s.get("enum").and_then(Value::as_array)
        && !options.contains(value)
    {
        let shown: Vec<String> = options.iter().map(Value::to_string).collect();
        return Err(format!("{}: must be one of {}", at(path), shown.join(", ")));
    }
    if let Some(expected) = s.get("const")
        && expected != value
    {
        return Err(format!("{}: must be {expected}", at(path)));
    }
    if let Some(text) = value.as_str() {
        let len = text.chars().count();
        if let Some(min) = s.get("minLength").and_then(Value::as_u64)
            && (len as u64) < min
        {
            return Err(format!("{}: must be at least {min} characters", at(path)));
        }
        if let Some(max) = s.get("maxLength").and_then(Value::as_u64)
            && (len as u64) > max
        {
            return Err(format!("{}: must be at most {max} characters", at(path)));
        }
        match s.get("format").and_then(Value::as_str) {
            // Surrounding whitespace is the action's to trim (it normalises emails).
            Some("email") if !looks_like_email(text.trim()) => {
                return Err(format!("{}: must be an email address", at(path)));
            }
            Some("uri") if !(text.starts_with("https://") || text.starts_with("http://")) => {
                return Err(format!("{}: must be an http(s) URL", at(path)));
            }
            _ => {}
        }
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = s.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            return Err(format!("{}: must be at least {min}", at(path)));
        }
        if let Some(max) = s.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            return Err(format!("{}: must be at most {max}", at(path)));
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(min) = s.get("minItems").and_then(Value::as_u64)
            && (items.len() as u64) < min
        {
            return Err(format!("{}: needs at least {min} items", at(path)));
        }
        if let Some(max) = s.get("maxItems").and_then(Value::as_u64)
            && (items.len() as u64) > max
        {
            return Err(format!("{}: takes at most {max} items", at(path)));
        }
        if let Some(item_schema) = s.get("items") {
            for (i, item) in items.iter().enumerate() {
                check(item_schema, item, &format!("{path}/{i}"))?;
            }
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = s.get("required").and_then(Value::as_array) {
            for name in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    return Err(format!("{path}/{name}: is required"));
                }
            }
        }
        let properties = s.get("properties").and_then(Value::as_object);
        let required: Vec<&str> = s
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        for (key, field) in object {
            let field_path = format!("{path}/{key}");
            // An optional, known field sent as `null` means "not given" (what models, MCP clients
            // and the `0` CLI send); the action reads it as absent.
            if field.is_null()
                && !required.contains(&key.as_str())
                && properties.is_some_and(|p| p.contains_key(key))
            {
                continue;
            }
            match properties.and_then(|p| p.get(key)) {
                Some(field_schema) => check(field_schema, field, &field_path)?,
                None => match s.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        // A malformed credential input can put the secret in a field
                        // name. Report only the containing object on these paths.
                        if has_write_only(schema) {
                            return Err(format!("{}: contains an unknown field", at(path)));
                        }
                        return Err(format!("{field_path}: is not a known field"));
                    }
                    Some(extra) if extra.is_object() => check(extra, field, &field_path)?,
                    _ => {}
                },
            }
        }
    }
    Ok(())
}

fn looks_like_email(s: &str) -> bool {
    let Some((local, domain)) = s.rsplit_once('@') else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !s.chars().any(char::is_whitespace)
}

/// Whether `schema` marks a property `writeOnly` anywhere: the input carries a secret (a
/// credential) that no surface which keeps or echoes inputs (the assistant's conversation, a
/// model provider) may be handed.
#[must_use]
pub fn has_write_only(schema: &Value) -> bool {
    match schema {
        Value::Object(map) => {
            map.get("writeOnly") == Some(&Value::Bool(true)) || map.values().any(has_write_only)
        }
        Value::Array(items) => items.iter().any(has_write_only),
        _ => false,
    }
}

/// What a redacted `writeOnly` value becomes.
pub const REDACTED: &str = "[redacted]";

/// The annotation an input property carries when it may hold a secret, depending on its siblings: a
/// list of conditions on the object that holds it, each matched against its siblings (every key of
/// the condition equal to the sibling's value; an object condition matches part of an object). The
/// assistant's kept copy keeps the value only when one condition matches and masks it otherwise: it
/// fails closed, as a call that says nothing may still set a secret (`variables.set` without `kind`
/// on an existing secret variable keeps it secret). `variables.set`'s `value` is kept for `{"kind":
/// "plain"}`, `{"kind": "reference"}` and a file that is not secret. An empty list keeps nothing:
/// `variables.import`'s `text` is masked whole, as a line of a multi-line quoted value can read
/// like an assignment; the import's answer names the entries.
pub const KEPT_WHEN: &str = "x-kept-when";

/// How deep redaction follows a schema (a cycle of `$ref`s ends here).
const REDACT_DEPTH: usize = 32;

/// How many schema nodes one redaction visits at most (`anyOf` of `$ref`s back to the root would
/// otherwise grow exponentially); past it, every part whose schema holds a secret is redacted
/// whole.
const REDACT_BUDGET: usize = 20_000;

/// Whether `schema` holds a `writeOnly` property, or (with `annotations`) a [`KEPT_WHEN`]
/// annotation, anywhere.
fn holds_secret(schema: &Value, annotations: bool) -> bool {
    match schema {
        Value::Object(map) => {
            map.get("writeOnly") == Some(&Value::Bool(true))
                || (annotations && map.contains_key(KEPT_WHEN))
                || map.values().any(|v| holds_secret(v, annotations))
        }
        Value::Array(items) => items.iter().any(|v| holds_secret(v, annotations)),
        _ => false,
    }
}

/// `value` with every part `schema` marks `writeOnly` replaced by [`REDACTED`], at any depth.
/// See [`Redaction`] for how the schema is followed.
#[must_use]
pub fn redact_write_only(schema: &Value, value: &Value) -> Value {
    Redaction::new(schema, false).run(value)
}

/// Whether `value` gives any input `schema` marks `writeOnly` (a credential): the assistant
/// refuses such a call, which only a model that ignored the schema it was shown can make.
#[must_use]
pub fn carries_write_only(schema: &Value, value: &Value) -> bool {
    let mut redaction = Redaction::new(schema, false);
    redaction.run(value);
    redaction.hits > 0
}

/// What the assistant keeps of a call: [`redact_write_only`], and also the values the schema's
/// [`KEPT_WHEN`] annotations say may be secret in this call. The call that runs is the one the
/// model sent; this copy is the one stored and sent back to the model.
#[must_use]
pub fn redact_kept(schema: &Value, value: &Value) -> Value {
    Redaction::new(schema, true).run(value)
}

/// Whether [`redact_kept`] hides anything of `value`: a kept call that did can no longer run as
/// the model sent it (the assistant refuses to run it from the kept copy).
#[must_use]
pub fn kept_hides(schema: &Value, value: &Value) -> bool {
    let mut redaction = Redaction::new(schema, true);
    redaction.run(value);
    redaction.hits > 0
}

/// One redaction of a value against its schema. The schema is followed through `properties` (with
/// every `patternProperties` too, as patterns are not matched here: more is redacted, never less),
/// `additionalProperties` and `patternProperties` for the other fields, `items` (one schema or one
/// per position), `prefixItems`, `contains`, `oneOf`/`anyOf`/`allOf`, `then`/`else`,
/// `dependentSchemas` (every branch) and local `$ref`s (`#/…`). A `$ref` that does not resolve, a
/// part deeper than [`REDACT_DEPTH`] or past [`REDACT_BUDGET`] visits is redacted whole when the
/// schema holds a secret: redaction fails closed.
struct Redaction<'a> {
    root: &'a Value,
    annotations: bool,
    secret_somewhere: bool,
    budget: usize,
    hits: usize,
}

impl<'a> Redaction<'a> {
    fn new(root: &'a Value, annotations: bool) -> Self {
        Self {
            root,
            annotations,
            secret_somewhere: holds_secret(root, annotations),
            budget: REDACT_BUDGET,
            hits: 0,
        }
    }

    fn run(&mut self, value: &Value) -> Value {
        if !self.secret_somewhere {
            return value.clone();
        }
        let root = self.root;
        self.at(root, value, 0)
    }

    fn hidden(&mut self) -> Value {
        self.hits += 1;
        Value::String(REDACTED.to_owned())
    }

    fn at(&mut self, schema: &Value, value: &Value, depth: usize) -> Value {
        let Some(map) = schema.as_object() else {
            return value.clone();
        };
        if map.get("writeOnly") == Some(&Value::Bool(true)) {
            // A credential input sent as `null` (some models send every property) gives none:
            // validation takes it as not given.
            return if value.is_null() {
                Value::Null
            } else {
                self.hidden()
            };
        }
        if depth >= REDACT_DEPTH || self.budget == 0 {
            return if holds_secret(schema, self.annotations) || map.contains_key("$ref") {
                self.hidden()
            } else {
                value.clone()
            };
        }
        self.budget -= 1;
        let next = depth + 1;
        let mut value = value.clone();
        if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
            match reference
                .strip_prefix('#')
                .and_then(|pointer| self.root.pointer(pointer))
            {
                Some(target) => value = self.at(target, &value, next),
                None => return self.hidden(),
            }
        }
        for combinator in ["oneOf", "anyOf", "allOf"] {
            for branch in map
                .get(combinator)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                value = self.at(branch, &value, next);
            }
        }
        for single in ["then", "else"] {
            if let Some(branch) = map.get(single) {
                value = self.at(branch, &value, next);
            }
        }
        for branch in map
            .get("dependentSchemas")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.values())
        {
            value = self.at(branch, &value, next);
        }
        match &mut value {
            Value::Object(fields) => self.fields(map, fields, next),
            Value::Array(items) => self.items(map, items, next),
            _ => {}
        }
        value
    }

    fn fields(
        &mut self,
        map: &serde_json::Map<String, Value>,
        fields: &mut serde_json::Map<String, Value>,
        next: usize,
    ) {
        let siblings = Value::Object(fields.clone());
        let properties = map.get("properties").and_then(Value::as_object);
        let extra = map.get("additionalProperties").filter(|e| e.is_object());
        let patterns: Vec<&Value> = map
            .get("patternProperties")
            .and_then(Value::as_object)
            .map(|p| p.values().collect())
            .unwrap_or_default();
        for (name, field) in fields.iter_mut() {
            let declared = properties.and_then(|p| p.get(name));
            if let Some(declared) = declared {
                if self.annotations && !kept_when(declared, &siblings) {
                    if !field.is_null() {
                        *field = self.hidden();
                    }
                    continue;
                }
                *field = self.at(declared, field, next);
            }
            for pattern in &patterns {
                *field = self.at(pattern, field, next);
            }
            if declared.is_none()
                && let Some(extra) = extra
            {
                *field = self.at(extra, field, next);
            }
        }
    }

    fn items(&mut self, map: &serde_json::Map<String, Value>, items: &mut [Value], next: usize) {
        let positional = map
            .get("prefixItems")
            .and_then(Value::as_array)
            .or_else(|| map.get("items").and_then(Value::as_array));
        let every = map.get("items").filter(|i| i.is_object());
        let contains = map.get("contains");
        for (i, item) in items.iter_mut().enumerate() {
            if let Some(at) = positional.and_then(|p| p.get(i)) {
                *item = self.at(at, item, next);
            } else if let Some(every) = every {
                *item = self.at(every, item, next);
            }
            if let Some(contains) = contains {
                *item = self.at(contains, item, next);
            }
        }
    }
}

/// Whether the kept copy may keep `property`'s value: it has no [`KEPT_WHEN`] annotation, or one
/// of its conditions matches the object that holds it. An annotation that is not a list keeps
/// nothing.
fn kept_when(property: &Value, siblings: &Value) -> bool {
    match property.get(KEPT_WHEN) {
        None => true,
        Some(Value::Array(conditions)) => conditions.iter().any(|c| matches_part(c, siblings)),
        Some(_) => false,
    }
}

/// Whether `value` holds `part`: equal, or for an object, every key of `part` held by the same key
/// of `value`.
fn matches_part(part: &Value, value: &Value) -> bool {
    match (part, value) {
        (Value::Object(want), Value::Object(have)) => want
            .iter()
            .all(|(k, w)| have.get(k).is_some_and(|h| matches_part(w, h))),
        _ => part == value,
    }
}

/// The input schema the assistant shows the model for an action whose `schema` has `writeOnly`
/// inputs: those inputs left out, so the model can still use every path that needs no credential
/// (generate an SSH key, connect a source that takes none, create a registry without a login). A
/// part that cannot be given without a `writeOnly` value (it requires one) is left out with it;
/// `None` when the input as a whole cannot (the action is not offered).
///
/// The inputs left out at one level are left out of the branches that apply to the same object too
/// (`oneOf`, `anyOf`, `allOf`, the conditionals): a `oneOf` branch that requires one is dropped, an
/// `allOf` part that does makes the whole input unusable.
#[must_use]
pub fn offered_schema(schema: &Value) -> Option<Value> {
    if !has_write_only(schema) {
        return Some(schema.clone());
    }
    without_write_only(schema, schema, 0, &[])
}

/// Whether `schema` names one of `names` anywhere: as a property it declares, one it requires,
/// or one a `dependentRequired` entry names. What decides whether a part may be shown as it is.
fn names_any(schema: &Value, names: &[String]) -> bool {
    if names.is_empty() {
        return false;
    }
    let is_one = |name: &str| names.iter().any(|n| n == name);
    let lists = |list: &Value| {
        list.as_array()
            .is_some_and(|l| l.iter().filter_map(Value::as_str).any(is_one))
    };
    match schema {
        Value::Object(map) => {
            map.get("required").is_some_and(lists)
                || map
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|p| p.keys().any(|k| is_one(k)))
                || map
                    .get("dependentRequired")
                    .and_then(Value::as_object)
                    .is_some_and(|d| d.iter().any(|(k, v)| is_one(k) || lists(v)))
                || map.values().any(|v| names_any(v, names))
        }
        Value::Array(items) => items.iter().any(|v| names_any(v, names)),
        _ => false,
    }
}

/// [`offered_schema`] of one part. `removed`: the inputs left out at the level of the object
/// this part applies to (it is one of that level's branches), which it may not declare or
/// require either.
#[allow(
    clippy::too_many_lines,
    reason = "one walk over the schema keywords reads better whole than split across helpers"
)]
fn without_write_only(
    root: &Value,
    schema: &Value,
    depth: usize,
    removed: &[String],
) -> Option<Value> {
    let Some(map) = schema.as_object() else {
        return Some(schema.clone());
    };
    if map.get("writeOnly") == Some(&Value::Bool(true)) {
        return None;
    }
    let required: Vec<&str> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    // A branch that requires an input left out where it applies cannot be given (nit A).
    if required.iter().any(|r| removed.iter().any(|n| n == r)) {
        return None;
    }
    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
        // A reference is shown as it is only when what it names holds no credential, and names
        // nothing left out.
        let target = reference
            .strip_prefix('#')
            .and_then(|pointer| root.pointer(pointer))?;
        if has_write_only(target) || names_any(target, removed) {
            return None;
        }
    }
    if !has_write_only(schema) && !names_any(schema, removed) {
        return Some(schema.clone());
    }
    if depth >= REDACT_DEPTH {
        return None;
    }
    let next = depth + 1;
    let mut out = map.clone();
    // What is left out at this level: what the enclosing level left out, and this level's own.
    let mut gone = removed.to_vec();
    if let Some(properties) = map.get("properties").and_then(Value::as_object) {
        let mut kept = serde_json::Map::new();
        for (name, property) in properties {
            if removed.contains(name) {
                continue;
            }
            match without_write_only(root, property, next, &[]) {
                Some(shown) => {
                    kept.insert(name.clone(), shown);
                }
                None if required.contains(&name.as_str()) => return None,
                None => gone.push(name.clone()),
            }
        }
        out.insert("properties".into(), Value::Object(kept));
    }
    // An input that needs one left out (`dependentRequired`, or a `dependentSchemas` entry that
    // cannot hold without it) cannot be given either, nor one that needs that one: it is offered as
    // `false`, and a required one leaves the action out (dropping the entry would accept it alone,
    // which the full schema refuses).
    let dependent_required = map.get("dependentRequired").and_then(Value::as_object);
    let dependent_schemas = map.get("dependentSchemas").and_then(Value::as_object);
    loop {
        let is_gone = |name: &str| gone.iter().any(|g| g == name);
        let mut more: Vec<String> = Vec::new();
        for (name, list) in dependent_required.into_iter().flatten() {
            let names = list.as_array().into_iter().flatten();
            if !is_gone(name) && names.filter_map(Value::as_str).any(is_gone) {
                more.push(name.clone());
            }
        }
        for (name, part) in dependent_schemas.into_iter().flatten() {
            if !is_gone(name)
                && !more.contains(name)
                && without_write_only(root, part, next, &gone).is_none()
            {
                more.push(name.clone());
            }
        }
        if more.is_empty() {
            break;
        }
        for name in more {
            if required.contains(&name.as_str()) {
                return None;
            }
            let properties = out
                .entry("properties")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(properties) = properties.as_object_mut() {
                properties.insert(name.clone(), Value::Bool(false));
            }
            gone.push(name);
        }
    }
    if let Some(extra) = map.get("additionalProperties").filter(|e| e.is_object()) {
        let shown = without_write_only(root, extra, next, &[]).unwrap_or(Value::Bool(false));
        out.insert("additionalProperties".into(), shown);
    }
    if let Some(patterns) = map.get("patternProperties").and_then(Value::as_object) {
        let kept: serde_json::Map<String, Value> = patterns
            .iter()
            .filter_map(|(p, s)| without_write_only(root, s, next, &[]).map(|s| (p.clone(), s)))
            .collect();
        out.insert("patternProperties".into(), Value::Object(kept));
    }
    for every in ["items", "contains"] {
        if let Some(items) = map.get(every).filter(|i| i.is_object()) {
            out.insert(every.into(), without_write_only(root, items, next, &[])?);
        }
    }
    for positional in ["items", "prefixItems"] {
        if let Some(each) = map.get(positional).and_then(Value::as_array) {
            let shown: Option<Vec<Value>> = each
                .iter()
                .map(|s| without_write_only(root, s, next, &[]))
                .collect();
            out.insert(positional.into(), Value::Array(shown?));
        }
    }
    for choice in ["oneOf", "anyOf"] {
        if let Some(branches) = map.get(choice).and_then(Value::as_array) {
            let shown: Vec<Value> = branches
                .iter()
                .filter_map(|b| without_write_only(root, b, next, &gone))
                .collect();
            if shown.is_empty() {
                return None;
            }
            out.insert(choice.into(), Value::Array(shown));
        }
    }
    if let Some(all) = map.get("allOf").and_then(Value::as_array) {
        let shown: Option<Vec<Value>> = all
            .iter()
            .map(|s| without_write_only(root, s, next, &gone))
            .collect();
        out.insert("allOf".into(), Value::Array(shown?));
    }
    // The conditionals, rewritten for a call that gives none of what is left out (dropping one
    // would accept calls the full schema refuses). A `then` or `else` that cannot hold without such
    // an input refuses what it applies to (`false`).
    let hides = |part: &Value| has_write_only(part) || names_any(part, &gone);
    let branch = |key: &str| {
        map.get(key).map(|part| {
            if hides(part) {
                without_write_only(root, part, next, &gone).unwrap_or(Value::Bool(false))
            } else {
                part.clone()
            }
        })
    };
    let (then, otherwise) = (branch("then"), branch("else"));
    let condition = match map.get("if") {
        Some(condition) if hides(condition) => assuming_absent(condition, &gone),
        Some(condition) => Absent::Is(condition.clone()),
        None => Absent::Is(Value::Bool(true)),
    };
    match condition {
        // An `if` that requires such an input never holds: its `else` applies always.
        Absent::Never => {
            for conditional in ["if", "then", "else"] {
                out.remove(conditional);
            }
            if let Some(otherwise) = otherwise {
                if otherwise == Value::Bool(false) {
                    return None;
                }
                let mut all = out
                    .get("allOf")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                all.push(otherwise);
                out.insert("allOf".into(), Value::Array(all));
            }
        }
        Absent::Is(condition) => {
            if map.contains_key("if") {
                out.insert("if".into(), condition);
            }
            for (key, part) in [("then", then), ("else", otherwise)] {
                if let Some(part) = part {
                    out.insert(key.into(), part);
                }
            }
        }
        Absent::Unknown => return None,
    }
    if let Some(negated) = map.get("not").filter(|n| hides(n)) {
        match assuming_absent(negated, &gone) {
            // What it negates never holds: it refuses nothing such a call gives.
            Absent::Never => {
                out.remove("not");
            }
            Absent::Is(negated) => {
                out.insert("not".into(), negated);
            }
            Absent::Unknown => return None,
        }
    }
    let is_gone = |name: &str| gone.iter().any(|g| g == name);
    if let Some(dependent) = dependent_schemas {
        let kept: serde_json::Map<String, Value> = dependent
            .iter()
            .filter(|&(name, _)| !is_gone(name))
            .filter_map(|(name, part)| {
                without_write_only(root, part, next, &gone).map(|shown| (name.clone(), shown))
            })
            .collect();
        out.insert("dependentSchemas".into(), Value::Object(kept));
    }
    if let Some(dependent) = dependent_required {
        // What is left names no input left out (those entries' inputs are `false` above).
        let kept: serde_json::Map<String, Value> = dependent
            .iter()
            .filter(|&(name, _)| !is_gone(name))
            .map(|(name, list)| (name.clone(), list.clone()))
            .collect();
        out.insert("dependentRequired".into(), Value::Object(kept));
    }
    Some(Value::Object(out))
}

/// What an `if` or a `not` says of a call that gives none of `gone` (spec 081).
enum Absent {
    /// It never holds: it requires one of them.
    Never,
    /// It holds as this does: the same without their `properties` entries, since a property
    /// that is not given holds against any schema.
    Is(Value),
    /// It names one of them elsewhere, where no rewrite follows: the action is not offered.
    Unknown,
}

fn assuming_absent(part: &Value, gone: &[String]) -> Absent {
    let Some(map) = part.as_object() else {
        return Absent::Is(part.clone());
    };
    let is_gone = |name: &str| gone.iter().any(|g| g == name);
    let required = map.get("required").and_then(Value::as_array);
    if required.is_some_and(|r| r.iter().filter_map(Value::as_str).any(is_gone)) {
        return Absent::Never;
    }
    let mut out = map.clone();
    if let Some(properties) = map.get("properties").and_then(Value::as_object) {
        let kept = properties
            .iter()
            .filter(|&(name, _)| !is_gone(name))
            .map(|(name, p)| (name.clone(), p.clone()))
            .collect();
        out.insert("properties".into(), Value::Object(kept));
    }
    let out = Value::Object(out);
    if has_write_only(&out) || names_any(&out, gone) {
        Absent::Unknown
    } else {
        Absent::Is(out)
    }
}

/// The first input `value` gives that `full` declares and `offered` leaves out, as a JSON pointer
/// (`/credential`, `/targets/1/key`), given as `null` too. `offered` is what the assistant showed
/// the model ([`offered_schema`] of `full`). A `null` there is not "not given": an action may read
/// it as "remove it" (`registry.update`'s `credential: null` removes the login), so the assistant
/// refuses such a call and names the input (spec 081). An input that is offered and sent as `null`
/// stays "not given" for [`validate`].
///
/// The two schemas are followed side by side, as [`offered_schema`] walks them. At each level,
/// the properties are those that some part of the level declares: the schema itself, what its
/// `$ref` names, its `oneOf`/`anyOf`/`allOf` branches, `then`/`else` and `dependentSchemas`. The
/// walk goes on into the properties both schemas declare, and into `items`/`prefixItems`. A field
/// that `full` does not declare falls to the level's `additionalProperties` and
/// `patternProperties`. When `offered` dropped any of those, such a field is named: patterns are
/// not matched, so more is refused, never less. The walk fails closed and names the place it got
/// to when a `$ref` does not resolve or the walk goes deeper than [`REDACT_DEPTH`].
#[must_use]
pub fn not_offered(full: &Value, offered: &Value, value: &Value) -> Option<String> {
    LeftOut { full, offered }.find(&[full], &[offered], value, "", 0)
}

/// One [`not_offered`] walk: the roots that `$ref`s resolve against.
struct LeftOut<'a> {
    full: &'a Value,
    offered: &'a Value,
}

/// The parts of the `schemas` that apply to one value: each schema, what its `$ref` names, its
/// combinators' branches and its conditionals' outcomes, followed the same way. `None` when a
/// `$ref` does not resolve against `root`, or the parts go deeper than [`REDACT_DEPTH`] or past
/// [`REDACT_BUDGET`].
fn parts<'a>(
    root: &'a Value,
    schemas: &[&'a Value],
) -> Option<Vec<&'a serde_json::Map<String, Value>>> {
    let mut out = Vec::new();
    let mut todo: Vec<(&Value, usize)> = schemas.iter().map(|s| (*s, 0)).collect();
    while let Some((schema, depth)) = todo.pop() {
        let Some(map) = schema.as_object() else {
            continue;
        };
        if depth >= REDACT_DEPTH || out.len() >= REDACT_BUDGET {
            return None;
        }
        out.push(map);
        let next = depth + 1;
        if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
            let target = reference
                .strip_prefix('#')
                .and_then(|pointer| root.pointer(pointer))?;
            todo.push((target, next));
        }
        for combinator in ["oneOf", "anyOf", "allOf"] {
            for branch in map
                .get(combinator)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                todo.push((branch, next));
            }
        }
        for single in ["then", "else"] {
            if let Some(branch) = map.get(single) {
                todo.push((branch, next));
            }
        }
        for branch in map
            .get("dependentSchemas")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.values())
        {
            todo.push((branch, next));
        }
    }
    Some(out)
}

/// What the `parts` of a level declare for the field `name`.
fn declared<'a>(parts: &[&'a serde_json::Map<String, Value>], name: &str) -> Vec<&'a Value> {
    parts
        .iter()
        .filter_map(|p| p.get("properties")?.get(name))
        .collect()
}

/// The schemas the `parts` of a level give the fields they do not declare.
fn extras<'a>(parts: &[&'a serde_json::Map<String, Value>]) -> Vec<&'a Value> {
    parts
        .iter()
        .flat_map(|p| {
            let extra = p.get("additionalProperties").filter(|e| e.is_object());
            let patterns = p
                .get("patternProperties")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|m| m.values());
            extra.into_iter().chain(patterns)
        })
        .collect()
}

/// The schemas the `parts` of a level give the item at `index`.
fn item_schemas<'a>(parts: &[&'a serde_json::Map<String, Value>], index: usize) -> Vec<&'a Value> {
    parts
        .iter()
        .flat_map(|p| {
            let positional = p
                .get("prefixItems")
                .and_then(Value::as_array)
                .or_else(|| p.get("items").and_then(Value::as_array))
                .and_then(|each| each.get(index));
            let every = p.get("items").filter(|i| i.is_object());
            positional.or(every).into_iter().chain(p.get("contains"))
        })
        .collect()
}

impl LeftOut<'_> {
    fn find(
        &self,
        full: &[&Value],
        offered: &[&Value],
        value: &Value,
        path: &str,
        depth: usize,
    ) -> Option<String> {
        // Nothing was left out below here.
        if full == offered {
            return None;
        }
        let here = || Some(at(path).to_owned());
        if depth >= REDACT_DEPTH {
            return here();
        }
        let (Some(full_parts), Some(offered_parts)) =
            (parts(self.full, full), parts(self.offered, offered))
        else {
            return here();
        };
        match value {
            Value::Object(fields) => fields.iter().find_map(|(name, field)| {
                let pointer = format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"));
                let (in_full, in_offered) =
                    (declared(&full_parts, name), declared(&offered_parts, name));
                let (full_next, offered_next) = if in_full.is_empty() {
                    let (full_extra, offered_extra) = (extras(&full_parts), extras(&offered_parts));
                    if offered_extra.len() < full_extra.len() {
                        return Some(pointer);
                    }
                    (full_extra, offered_extra)
                } else if in_offered.is_empty() {
                    return Some(pointer);
                } else {
                    (in_full, in_offered)
                };
                self.find(&full_next, &offered_next, field, &pointer, depth + 1)
            }),
            Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
                self.find(
                    &item_schemas(&full_parts, index),
                    &item_schemas(&offered_parts, index),
                    item,
                    &format!("{path}/{index}"),
                    depth + 1,
                )
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        REDACTED, carries_write_only, has_write_only, kept_hides, not_offered, offered_schema,
        redact_kept, redact_write_only, validate,
    };

    #[test]
    fn unknown_field_names_cannot_reflect_credentials_in_validation_errors() {
        let schema = json!({"type":"object","additionalProperties":false,
            "properties":{"fields":{"type":"object","writeOnly":true,"additionalProperties":false,
            "properties":{"token":{"type":"string","writeOnly":true}}}}});
        for value in [
            json!({"misplaced-credential":1}),
            json!({"fields":{"misplaced-credential":1}}),
        ] {
            let reason = validate(&schema, &value).unwrap_err();
            assert!(!reason.contains("misplaced-credential"));
            assert!(reason.contains("unknown field"));
        }
    }

    /// The model is shown an action without its `writeOnly` inputs, and without a part that cannot
    /// be given without one; an action that cannot be used without one is not shown at all. A call
    /// that gives one anyway is recognised.
    #[test]
    fn the_offered_schema_leaves_out_credentials_and_what_needs_them() {
        // Like `compute.servers.ssh.set`: the key is optional (left out: One generates one).
        let ssh = json!({ "type": "object", "properties": {
            "server": { "type": "string" }, "host": { "type": "string" },
            "private_key": { "type": "string", "writeOnly": true }
        }, "required": ["server", "host"], "additionalProperties": false });
        let shown = offered_schema(&ssh).unwrap();
        assert!(shown["properties"].get("private_key").is_none(), "{shown}");
        assert_eq!(shown["properties"]["host"], json!({ "type": "string" }));
        assert_eq!(shown["required"], json!(["server", "host"]));
        assert!(!has_write_only(&shown));
        // Like a registry: a login object that requires its password goes as a whole.
        let registry = json!({ "type": "object", "properties": {
            "name": { "type": "string" },
            "credential": { "type": ["object", "null"], "properties": {
                "username": { "type": "string" },
                "password": { "type": "string", "writeOnly": true } },
                "required": ["username", "password"] }
        }, "required": ["name"] });
        let shown = offered_schema(&registry).unwrap();
        assert!(shown["properties"].get("credential").is_none(), "{shown}");
        assert!(shown["properties"].get("name").is_some());
        // Like `accounts.connect`: the credential is required, so nothing useful is left.
        let connect = json!({ "type": "object", "properties": {
            "provider": { "type": "string" },
            "fields": { "type": "object", "writeOnly": true }
        }, "required": ["provider", "fields"] });
        assert_eq!(offered_schema(&connect), None);
        // A list whose items need a credential, a map of credentials, and a choice.
        let nested = json!({ "type": "object", "properties": {
            "hooks": { "type": "array", "items": { "type": "object", "properties": {
                "secret": { "type": "string", "writeOnly": true } }, "required": ["secret"] } },
            "map": { "type": "object", "additionalProperties": { "type": "string", "writeOnly": true } },
            "either": { "oneOf": [ { "type": "string", "writeOnly": true }, { "type": "integer" } ] }
        } });
        let shown = offered_schema(&nested).unwrap();
        assert!(shown["properties"].get("hooks").is_none(), "{shown}");
        assert_eq!(
            shown["properties"]["map"]["additionalProperties"],
            json!(false)
        );
        assert_eq!(
            shown["properties"]["either"]["oneOf"],
            json!([{ "type": "integer" }])
        );
        // Control: a schema with no credential is shown as it is.
        let plain = json!({ "type": "object", "properties": { "a": { "type": "string" } } });
        assert_eq!(offered_schema(&plain), Some(plain));
        // A call that gives the left-out key anyway carries a write-only input; one without it
        // does not (control).
        let with_key = json!({ "server": "srv_1", "host": "h", "private_key": "SENTINEL" });
        assert!(carries_write_only(&ssh, &with_key));
        assert!(!carries_write_only(
            &ssh,
            &json!({ "server": "srv_1", "host": "h" })
        ));
    }

    /// A value an input's annotations say is secret in this call is masked in the kept copy:
    /// `x-kept-when` (kept only when a sibling says it is not secret; a call that says nothing is
    /// masked; an empty list masks it always, as `variables.import`'s `text` is). Controls: the
    /// same input with a plain or a non-secret file sibling is kept, the text's siblings are kept,
    /// and the writeOnly redaction alone ignores the annotations.
    #[test]
    fn the_kept_copy_masks_what_the_annotations_say_is_secret() {
        let set = json!({ "type": "object", "properties": {
            "name": { "type": "string" },
            "kind": { "type": "string" },
            "file": { "type": "object" },
            "value": { "type": "string",
                       "x-kept-when": [ { "kind": "plain" }, { "file": { "secret": false } } ] }
        } });
        let secret = json!({ "name": "DB_PASSWORD", "kind": "secret", "value": "SENTINEL-1" });
        let kept = redact_kept(&set, &secret);
        assert_eq!(kept["value"], json!(REDACTED));
        assert_eq!(kept["name"], json!("DB_PASSWORD"));
        assert!(kept_hides(&set, &secret));
        let file = json!({ "name": "TLS", "file": { "mount_path": "/k", "secret": true },
                           "value": "SENTINEL-2" });
        assert_eq!(redact_kept(&set, &file)["value"], json!(REDACTED));
        let unsaid = json!({ "name": "DB_PASSWORD", "value": "SENTINEL-3" });
        assert_eq!(redact_kept(&set, &unsaid)["value"], json!(REDACTED));
        let plain = json!({ "name": "MODE", "kind": "plain", "value": "fast" });
        assert_eq!(redact_kept(&set, &plain), plain);
        assert!(!kept_hides(&set, &plain));
        let shown = json!({ "name": "CONF", "file": { "mount_path": "/c", "secret": false },
                            "value": "a = 1" });
        assert_eq!(redact_kept(&set, &shown), shown);
        assert_eq!(redact_write_only(&set, &secret), secret);
        let odd = json!({ "type": "object", "properties": {
            "value": { "type": "string", "x-kept-when": "plain" } } });
        assert_eq!(
            redact_kept(&odd, &json!({ "value": "SENTINEL-4" }))["value"],
            json!(REDACTED)
        );

        // A line inside a multi-line quoted value can read like an assignment (the last line of
        // a base64 key, padded with `=`): the text is kept as nothing but the mask.
        let import = json!({ "type": "object", "properties": {
            "text": { "type": "string", "x-kept-when": [] },
            "apply": { "type": "boolean" } } });
        let text = "# the database\nexport DB_URL=postgres://u:SENTINEL-3@db/x\nAPI_KEY = \"SENTINEL-4\"\nMULTI=\"a\nSENTINEL5=\"\n\nPORT=8080";
        let call = json!({ "text": text, "apply": true });
        let kept = redact_kept(&import, &call);
        assert_eq!(kept, json!({ "text": REDACTED, "apply": true }));
        assert!(kept_hides(&import, &call));
    }

    /// Redaction fails closed and stays bounded. A `$ref` that does not resolve redacts the whole
    /// value when the schema holds a credential anywhere (control: it is kept when it holds none);
    /// `patternProperties` apply to declared properties too; an `anyOf` of references back to the
    /// root ends quickly, with the credential redacted.
    #[test]
    fn redaction_fails_closed_and_stays_bounded() {
        let dangling = json!({ "type": "object", "properties": {
            "login": { "$ref": "#/$defs/missing" },
            "pin": { "type": "string", "writeOnly": true } } });
        let redacted = redact_write_only(&dangling, &json!({ "login": { "token": "SENTINEL-1" } }));
        assert!(!redacted.to_string().contains("SENTINEL"), "{redacted}");
        let harmless =
            json!({ "type": "object", "properties": { "login": { "$ref": "#/nowhere" } } });
        assert_eq!(
            redact_write_only(&harmless, &json!({ "login": "kept" })),
            json!({ "login": "kept" })
        );
        let patterned = json!({ "type": "object",
            "properties": { "api_token": { "type": "string" } },
            "patternProperties": { "_token$": { "type": "string", "writeOnly": true } } });
        let redacted = redact_write_only(&patterned, &json!({ "api_token": "SENTINEL-2" }));
        assert_eq!(redacted["api_token"], json!(REDACTED));
        let growing = json!({ "type": "object", "properties": {
            "a": { "anyOf": [ { "$ref": "#" }, { "$ref": "#" }, { "$ref": "#" } ] },
            "secret": { "type": "string", "writeOnly": true } } });
        let mut deep = json!({ "secret": "SENTINEL-3" });
        for _ in 0..40 {
            deep = json!({ "a": deep, "secret": "SENTINEL-4" });
        }
        let started = std::time::Instant::now();
        let redacted = redact_write_only(&growing, &deep);
        assert!(
            started.elapsed() < std::time::Duration::from_mins(1),
            "{:?}",
            started.elapsed()
        );
        assert!(!redacted.to_string().contains("SENTINEL"));
    }

    #[test]
    fn write_only_inputs_are_found_and_redacted_at_any_depth() {
        let schema = json!({ "type": "object", "properties": {
            "provider": { "type": "string" },
            "fields": { "type": "object", "writeOnly": true },
            "nested": { "type": "object", "properties": { "key": { "type": "string", "writeOnly": true } } }
        } });
        assert!(has_write_only(&schema));
        let value = json!({ "provider": "fake", "fields": { "token": "SENTINEL" },
                            "nested": { "key": "SENTINEL-2", "plain": "x" } });
        let redacted = redact_write_only(&schema, &value);
        assert!(!redacted.to_string().contains("SENTINEL"), "{redacted}");
        assert_eq!(redacted["fields"], json!(REDACTED));
        assert_eq!(redacted["nested"]["key"], json!(REDACTED));
        // Controls: other fields stay, and a schema without writeOnly has none.
        assert_eq!(redacted["provider"], json!("fake"));
        assert_eq!(redacted["nested"]["plain"], json!("x"));
        assert!(!has_write_only(
            &json!({ "type": "object", "properties": { "a": { "type": "string" } } })
        ));
    }

    /// Spec 081: redaction follows every way a schema reaches a value: `items` (also a
    /// list of item schemas), `additionalProperties`, `patternProperties`, `oneOf`/`anyOf`/`allOf`
    /// and a local `$ref` (a cycle of references ends in redaction, never a loop). Controls: the
    /// plain fields beside each stay as they are.
    #[test]
    fn redaction_follows_items_combinators_and_references() {
        let schema = json!({ "type": "object", "properties": {
            "list": { "type": "array", "items": { "type": "object", "properties": {
                "token": { "type": "string", "writeOnly": true }, "name": { "type": "string" } } } },
            "pair": { "type": "array", "items": [ { "type": "string" }, { "type": "string", "writeOnly": true } ] },
            "map": { "type": "object", "additionalProperties": { "type": "string", "writeOnly": true } },
            "pattern": { "type": "object", "patternProperties": { "^k": { "type": "string", "writeOnly": true } } },
            "either": { "oneOf": [ { "type": "object", "properties": {
                "password": { "type": "string", "writeOnly": true }, "user": { "type": "string" } } },
                { "type": "null" } ] },
            "any": { "anyOf": [ { "type": "string", "writeOnly": true }, { "type": "integer" } ] },
            "all": { "allOf": [ { "type": "object", "properties": { "key": { "writeOnly": true } } } ] },
            "linked": { "$ref": "#/$defs/login" },
            "looped": { "$ref": "#/$defs/loop" }
        }, "$defs": {
            "login": { "type": "object", "properties": {
                "secret": { "type": "string", "writeOnly": true }, "id": { "type": "string" } } },
            "loop": { "type": "object", "properties": {
                "next": { "$ref": "#/$defs/loop" }, "pin": { "type": "string", "writeOnly": true } } }
        } });
        let value = json!({
            "list": [ { "token": "S1", "name": "a" }, { "token": "S2", "name": "b" } ],
            "pair": [ "plain", "S3" ],
            "map": { "x": "S4", "y": "S5" },
            "pattern": { "k1": "S6" },
            "either": { "password": "S7", "user": "u" },
            "any": "S8",
            "all": { "key": "S9" },
            "linked": { "secret": "S10", "id": "i" },
            "looped": { "pin": "S11", "next": { "pin": "S12", "next": { "pin": "S13" } } }
        });
        let redacted = redact_write_only(&schema, &value);
        for n in 1..=13 {
            assert!(
                !redacted.to_string().contains(&format!("\"S{n}\"")),
                "S{n}: {redacted}"
            );
        }
        assert_eq!(redacted["list"][1]["name"], json!("b"));
        assert_eq!(redacted["pair"][0], json!("plain"));
        assert_eq!(redacted["either"]["user"], json!("u"));
        assert_eq!(redacted["linked"]["id"], json!("i"));
        assert_eq!(redacted["list"][0]["token"], json!(REDACTED));
        // A value with no schema to follow is kept (control).
        assert_eq!(
            redact_write_only(&json!({ "type": "object" }), &json!({ "a": "b" })),
            json!({ "a": "b" })
        );
    }

    #[test]
    fn objects_fields_and_limits() {
        let schema = json!({
            "type": "object",
            "properties": {
                "email": { "type": "string", "format": "email" },
                "role": { "type": "string", "enum": ["member", "admin"], "default": "member" },
                "count": { "type": "integer", "minimum": 1, "maximum": 10 },
                "tags": { "type": "array", "items": { "type": "string", "maxLength": 3 }, "maxItems": 2 }
            },
            "required": ["email"],
            "additionalProperties": false
        });
        assert!(validate(&schema, &json!({ "email": "a@b.co" })).is_ok());
        assert!(
            validate(
                &schema,
                &json!({ "email": "a@b.co", "role": "admin", "count": 3, "tags": ["x"] })
            )
            .is_ok()
        );
        let err = |v| validate(&schema, &v).unwrap_err();
        assert_eq!(err(json!({})), "/email: is required");
        assert_eq!(
            err(json!({ "email": 3 })),
            "/email: must be string (got integer)"
        );
        assert_eq!(
            err(json!({ "email": "nope" })),
            "/email: must be an email address"
        );
        assert!(err(json!({ "email": "a@b.co", "role": "owner" })).contains("one of"));
        assert_eq!(
            err(json!({ "email": "a@b.co", "x": 1 })),
            "/x: is not a known field"
        );
        assert_eq!(
            err(json!({ "email": "a@b.co", "count": 0 })),
            "/count: must be at least 1"
        );
        assert_eq!(
            err(json!({ "email": "a@b.co", "count": 1.5 })),
            "/count: must be integer (got number)"
        );
        assert_eq!(
            err(json!({ "email": "a@b.co", "tags": ["long"] })),
            "/tags/0: must be at most 3 characters"
        );
        assert_eq!(
            err(json!({ "email": "a@b.co", "tags": ["a", "b", "c"] })),
            "/tags: takes at most 2 items"
        );
        assert_eq!(
            validate(&schema, &json!("x")).unwrap_err(),
            "input: must be object (got string)"
        );
        assert!(
            validate(&schema, &json!({ "email": " a@b.co ", "count": null })).is_ok(),
            "null means not given; emails are trimmed by the action"
        );
        assert_eq!(
            err(json!({ "email": null })),
            "/email: must be string (got null)",
            "a required field stays required"
        );
    }

    #[test]
    fn open_schemas_accept_and_annotations_are_ignored() {
        assert!(validate(&json!({}), &json!({ "anything": [1, 2] })).is_ok());
        assert!(validate(&json!(true), &json!(null)).is_ok());
        assert!(validate(&json!(false), &json!(null)).is_err());
        let typed = json!({ "type": ["string", "null"], "description": "optional" });
        assert!(validate(&typed, &json!(null)).is_ok());
        assert!(validate(&typed, &json!(1)).is_err());
    }

    /// A `oneOf`/`anyOf` branch that requires an input the model is not shown is left out of what
    /// it is shown (the branch cannot be taken without the credential), and an `allOf` part that
    /// requires one leaves the action out. Control: a branch that requires a shown input stays.
    #[test]
    fn a_branch_that_requires_a_removed_input_is_left_out() {
        let schema = |choice: &str| {
            json!({ "type": "object", "properties": {
                "host": { "type": "string" },
                "token": { "type": "string", "writeOnly": true }
            }, choice: [ { "required": ["token"] }, { "required": ["host"] } ] })
        };
        for choice in ["oneOf", "anyOf"] {
            let shown = offered_schema(&schema(choice)).unwrap();
            assert_eq!(
                shown[choice],
                json!([{ "required": ["host"] }]),
                "{choice}: {shown}"
            );
            assert!(!shown.to_string().contains("token"), "{choice}: {shown}");
        }
        let all = json!({ "type": "object", "properties": {
            "host": { "type": "string" },
            "token": { "type": "string", "writeOnly": true }
        }, "allOf": [ { "required": ["token"] } ] });
        assert_eq!(offered_schema(&all), None);
        let only = json!({ "type": "object", "properties": {
            "token": { "type": "string", "writeOnly": true }
        }, "oneOf": [ { "required": ["token"] } ] });
        assert_eq!(offered_schema(&only), None, "no branch can be taken");
        // A conditional whose `if` requires it never applies: it goes, its `then` with it. An input
        // that needs it (`dependentRequired`) cannot be given either, nor one that needs that one.
        let conditional = json!({ "type": "object", "properties": {
            "host": { "type": "string" }, "port": { "type": "integer" },
            "name": { "type": "string" },
            "token": { "type": "string", "writeOnly": true }
        }, "if": { "required": ["token"] }, "then": { "required": ["host"] },
           "dependentRequired": { "host": ["token"], "port": ["host"] } });
        let shown = offered_schema(&conditional).unwrap();
        assert!(
            shown.get("if").is_none() && shown.get("then").is_none(),
            "{shown}"
        );
        assert_eq!(shown["dependentRequired"], json!({}));
        assert_eq!(shown["properties"]["host"], json!(false), "{shown}");
        assert_eq!(shown["properties"]["port"], json!(false), "{shown}");
        assert_eq!(shown["properties"]["name"], json!({ "type": "string" }));
        assert!(!shown.to_string().contains("token"), "{shown}");
    }

    /// Whether `value` holds against `schema`, for the keywords [`offered_schema`] rewrites
    /// (the platform's [`validate`] reads a smaller subset): booleans, `type: object`,
    /// `properties`, `required`, `const`, `allOf`/`anyOf`/`oneOf`, `not`, `if`/`then`/`else`,
    /// `dependentRequired` and `dependentSchemas`. Test-only.
    fn holds(schema: &serde_json::Value, value: &serde_json::Value) -> bool {
        use serde_json::Value;
        let Some(s) = schema.as_object() else {
            return schema != &Value::Bool(false);
        };
        let fields = value.as_object();
        let has = |name: &str| fields.is_some_and(|f| f.contains_key(name));
        let names = |list: &Value| -> Vec<String> {
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        if s.get("type").and_then(Value::as_str) == Some("object") && fields.is_none() {
            return false;
        }
        if s.get("const").is_some_and(|c| c != value) {
            return false;
        }
        if s.get("required")
            .is_some_and(|r| !names(r).iter().all(|n| has(n)))
        {
            return false;
        }
        if let (Some(props), Some(f)) = (s.get("properties").and_then(Value::as_object), fields)
            && props
                .iter()
                .any(|(name, p)| f.get(name).is_some_and(|v| !holds(p, v)))
        {
            return false;
        }
        if let Some(dependent) = s.get("dependentRequired").and_then(Value::as_object)
            && dependent
                .iter()
                .any(|(name, list)| has(name) && !names(list).iter().all(|n| has(n)))
        {
            return false;
        }
        if let Some(dependent) = s.get("dependentSchemas").and_then(Value::as_object)
            && dependent
                .iter()
                .any(|(name, part)| has(name) && !holds(part, value))
        {
            return false;
        }
        let parts = |key: &str| {
            s.get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        if !parts("allOf").iter().all(|p| holds(p, value)) {
            return false;
        }
        if s.contains_key("anyOf") && !parts("anyOf").iter().any(|p| holds(p, value)) {
            return false;
        }
        if s.contains_key("oneOf") && parts("oneOf").iter().filter(|p| holds(p, value)).count() != 1
        {
            return false;
        }
        if s.get("not").is_some_and(|n| holds(n, value)) {
            return false;
        }
        if let Some(condition) = s.get("if") {
            let branch = if holds(condition, value) {
                "then"
            } else {
                "else"
            };
            if s.get(branch).is_some_and(|b| !holds(b, value)) {
                return false;
            }
        }
        true
    }

    /// Spec 081: the offered schema never accepts a call the full schema refuses. Where leaving a
    /// removed input out of a `dependentRequired` entry, a `dependentSchemas` entry, `then`/`else`,
    /// `if` or `not` would loosen it, the constraint is rewritten without the input, or the action
    /// is not offered. Each case is checked on calls the assistant can make (without the removed
    /// input): what the full schema refuses, the offered one refuses. Control: what the full schema
    /// takes, the offered one takes, and a constraint that names no removed input is offered
    /// unchanged.
    #[test]
    fn the_offered_schema_never_accepts_what_the_full_one_refuses() {
        let props = json!({
            "host": { "type": "string" }, "port": { "type": "integer" },
            "method": { "type": "string" }, "name": { "type": "string" },
            "token": { "type": "string", "writeOnly": true }
        });
        let with = |extra: serde_json::Value| {
            let mut schema = json!({ "type": "object", "properties": props });
            for (k, v) in extra.as_object().unwrap() {
                schema[k] = v.clone();
            }
            schema
        };
        let calls = [
            json!({}),
            json!({ "host": "h" }),
            json!({ "port": 1 }),
            json!({ "host": "h", "port": 1 }),
            json!({ "method": "key" }),
            json!({ "method": "none" }),
            json!({ "method": "key", "host": "h" }),
            json!({ "name": "n" }),
            json!({ "name": "n", "host": "h" }),
        ];
        let cases = [
            (
                "dependentRequired, chained",
                with(json!({
                "dependentRequired": { "host": ["token"], "port": ["host"] } })),
            ),
            (
                "dependentSchemas",
                with(json!({
                "dependentSchemas": { "host": { "required": ["token"] },
                                      "name": { "required": ["method"] } } })),
            ),
            (
                "then requires it",
                with(json!({
                "if": { "properties": { "method": { "const": "key" } }, "required": ["method"] },
                "then": { "required": ["token"] } })),
            ),
            (
                "else, under an if that requires it",
                with(json!({
                "if": { "required": ["token"] }, "then": { "required": ["port"] },
                "else": { "required": ["host"] } })),
            ),
            (
                "if names it as a property only",
                with(json!({
                "if": { "properties": { "token": { "const": "x" } } },
                "then": { "required": ["host"] } })),
            ),
            (
                "not names it as a property",
                with(json!({
                "not": { "properties": { "token": { "const": "x" } }, "required": ["port"] } })),
            ),
            (
                "not requires it",
                with(json!({ "not": { "required": ["token", "host"] } })),
            ),
        ];
        for (case, full) in &cases {
            let offered = offered_schema(full).unwrap_or_else(|| panic!("{case}: not offered"));
            assert!(!offered.to_string().contains("token"), "{case}: {offered}");
            for call in &calls {
                assert_eq!(
                    holds(&offered, call),
                    holds(full, call),
                    "{case}: {call} against {offered}"
                );
            }
        }

        // An `if` that names it where no rewrite can follow: the action is not offered.
        let unknown = with(json!({
            "if": { "anyOf": [ { "required": ["token"] }, { "required": ["host"] } ] },
            "then": { "required": ["port"] } }));
        assert_eq!(offered_schema(&unknown), None);
        // Required, but needs it: not offered.
        let needed =
            with(json!({ "required": ["host"], "dependentRequired": { "host": ["token"] } }));
        assert_eq!(offered_schema(&needed), None);

        // Control: constraints that name no removed input are offered as they are.
        let plain = with(json!({
            "if": { "properties": { "method": { "const": "x" } } },
            "then": { "required": ["host"] }, "else": { "required": ["port"] },
            "dependentRequired": { "port": ["host"] }, "not": { "required": ["name"] } }));
        let offered = offered_schema(&plain).unwrap();
        for keyword in ["if", "then", "else", "dependentRequired", "not"] {
            assert_eq!(offered[keyword], plain[keyword], "{keyword}");
        }
        assert_eq!(offered["properties"]["host"], json!({ "type": "string" }));
    }

    /// A removed input sent as `null` (some models send every property) gives no credential: it is
    /// neither refused nor counted as hidden, and the kept copy keeps the `null`. Control: a value
    /// in it is still a credential.
    #[test]
    fn a_credential_input_sent_as_null_gives_no_credential() {
        let ssh = json!({ "type": "object", "properties": {
            "host": { "type": "string" },
            "private_key": { "type": "string", "writeOnly": true }
        } });
        let null = json!({ "host": "h", "private_key": null });
        assert!(!carries_write_only(&ssh, &null));
        assert!(!kept_hides(&ssh, &null));
        assert_eq!(redact_kept(&ssh, &null), null);
        let given = json!({ "host": "h", "private_key": "SENTINEL-NIT-C" });
        assert!(carries_write_only(&ssh, &given));
        assert_eq!(redact_kept(&ssh, &given)["private_key"], json!(REDACTED));
    }

    /// Spec 081: an input the offered schema leaves out is named when a call gives it, as `null`
    /// too (`registry.update`'s `credential: null` clears the login), at any depth: in an item,
    /// behind a `$ref`, in a `oneOf` branch that was dropped, and as an extra field whose schema
    /// was replaced by `false`. Controls: an offered input sent as `null`, an absent one and a
    /// schema with nothing left out name nothing.
    #[test]
    fn an_input_left_out_of_the_offered_schema_is_named_even_as_null() {
        let named = |full: &serde_json::Value, value: serde_json::Value| {
            let offered = offered_schema(full).expect("offered");
            not_offered(full, &offered, &value)
        };
        let update = json!({ "type": "object", "properties": {
            "registry": { "type": "string" },
            "namespace": { "type": ["string", "null"] },
            "credential": { "type": ["object", "null"], "properties": {
                "username": { "type": "string" },
                "password": { "type": "string", "writeOnly": true }
            }, "required": ["username", "password"] }
        }, "required": ["registry"], "additionalProperties": false });
        assert_eq!(
            named(&update, json!({ "registry": "r", "credential": null })).as_deref(),
            Some("/credential")
        );
        // Without `additionalProperties: false` too: validation would let it through.
        let mut open = update.clone();
        open.as_object_mut().unwrap().remove("additionalProperties");
        let value = json!({ "registry": "r", "credential": null });
        assert!(validate(&offered_schema(&open).unwrap(), &value).is_ok());
        assert_eq!(named(&open, value).as_deref(), Some("/credential"));
        // Controls: an offered input as `null`, and the input left out absent.
        assert_eq!(
            named(&update, json!({ "registry": "r", "namespace": null })),
            None
        );
        assert_eq!(named(&update, json!({ "registry": "r" })), None);

        let nested = json!({ "type": "object", "properties": {
            "targets": { "type": "array", "items": { "type": "object", "properties": {
                "host": { "type": "string" },
                "key": { "type": "string", "writeOnly": true }
            } } }
        } });
        assert_eq!(
            named(
                &nested,
                json!({ "targets": [{ "host": "a" }, { "host": "b", "key": null }] })
            )
            .as_deref(),
            Some("/targets/1/key")
        );
        assert_eq!(
            named(&nested, json!({ "targets": [{ "host": "a" }] })),
            None
        );

        let referenced = json!({
            "$defs": { "login": { "type": "object", "properties": {
                "user": { "type": "string" }, "pass": { "type": "string", "writeOnly": true }
            }, "required": ["user", "pass"] } },
            "type": "object",
            "properties": { "name": { "type": "string" }, "login": { "$ref": "#/$defs/login" } }
        });
        assert_eq!(
            named(&referenced, json!({ "name": "n", "login": null })).as_deref(),
            Some("/login")
        );

        let branches = json!({ "type": "object", "oneOf": [
            { "properties": { "name": { "type": "string" } }, "required": ["name"] },
            { "properties": { "token": { "type": "string", "writeOnly": true } },
              "required": ["token"] }
        ] });
        assert_eq!(
            named(&branches, json!({ "name": "n", "token": null })).as_deref(),
            Some("/token")
        );
        assert_eq!(named(&branches, json!({ "name": "n" })), None);

        let extra = json!({ "type": "object", "properties": { "name": { "type": "string" } },
            "additionalProperties": { "type": "string", "writeOnly": true } });
        assert_eq!(
            named(&extra, json!({ "name": "n", "API_KEY": null })).as_deref(),
            Some("/API_KEY")
        );

        // A schema with no credential input leaves nothing out.
        let plain = json!({ "type": "object", "properties": { "name": { "type": "string" } } });
        assert_eq!(named(&plain, json!({ "name": null, "other": null })), None);
    }
}
