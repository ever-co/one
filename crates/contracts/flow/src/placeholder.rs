//! Placeholders: `{{ ns.path }}` inside a document's strings.
//!
//! Four namespaces (spec 082 decision 3): `trigger.<field>` (what the event carried, as the
//! trigger kinds declare it), `inputs.<name>`, `steps.<id>.<output>` (a declared output of an
//! earlier step) and `workspace.id` / `workspace.name`. A path is dot-separated words of
//! lower-case letters, digits and `_`; there are no operators and no functions. Text written as
//! `${{ … }}` is the variables' grammar (spec 030 / H09) and passes through untouched to the
//! action that receives it, so a variable keeps its reference.
//!
//! [`references`] reads a string in one pass (linear in its length). [`resolve`] replaces every
//! placeholder of a value against a [`Scope`] when a step starts: a string that is exactly one
//! placeholder becomes the referenced value itself (a number stays a number); a placeholder inside
//! longer text is written into it as text. Something a placeholder names but the scope lacks is
//! [`Unresolved`]: the validator refuses such a reference when the document is saved, so at run
//! time it only happens for an output a skipped step never produced.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// The four namespaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Namespace {
    /// What started the run.
    Trigger,
    /// The run's inputs.
    Inputs,
    /// Earlier steps' outputs.
    Steps,
    /// The workspace the run belongs to.
    Workspace,
}

impl Namespace {
    /// The word written before the first dot.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trigger => "trigger",
            Self::Inputs => "inputs",
            Self::Steps => "steps",
            Self::Workspace => "workspace",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "trigger" => Self::Trigger,
            "inputs" => Self::Inputs,
            "steps" => Self::Steps,
            "workspace" => Self::Workspace,
            _ => return None,
        })
    }
}

/// One placeholder found in a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// Its namespace.
    pub namespace: Namespace,
    /// The words after the namespace (`["deploy", "address"]` for `steps.deploy.address`).
    pub path: Vec<String>,
    /// Where `{{` starts, in bytes.
    pub start: usize,
    /// Just after `}}`, in bytes.
    pub end: usize,
}

impl Reference {
    /// The placeholder as a person writes it, without spaces (`{{steps.deploy.address}}`).
    #[must_use]
    pub fn text(&self) -> String {
        format!("{{{{{}}}}}", self.dotted())
    }

    /// `ns.path` (`steps.deploy.address`).
    #[must_use]
    pub fn dotted(&self) -> String {
        let mut out = self.namespace.as_str().to_owned();
        for word in &self.path {
            out.push('.');
            out.push_str(word);
        }
        out
    }
}

/// A string that is not a valid use of placeholders.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason} (at byte {at})")]
pub struct Malformed {
    /// Where the bad placeholder starts, in bytes.
    pub at: usize,
    /// What is wrong, in words.
    pub reason: String,
}

/// Every placeholder in `text`, in order, in one pass.
///
/// # Errors
/// [`Malformed`] for `{{` without `}}`, an empty placeholder, an unknown namespace, a namespace
/// with no path, or a character outside `[a-z0-9_.]` (spaces next to the braces are fine).
pub fn references(text: &str) -> Result<Vec<Reference>, Malformed> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find("{{") {
        let start = from + found;
        let close = text[start + 2..].find("}}").map(|i| start + 2 + i);
        // `${{ … }}` belongs to the variables' grammar: passed through as written.
        if start > 0 && text.as_bytes()[start - 1] == b'$' {
            from = close.map_or(text.len(), |c| c + 2);
            continue;
        }
        let Some(close) = close else {
            return Err(Malformed {
                at: start,
                reason: "`{{` is not closed by `}}`".to_owned(),
            });
        };
        let inner = text[start + 2..close].trim_matches(' ');
        out.push(parse_inner(inner, start, close + 2)?);
        from = close + 2;
    }
    Ok(out)
}

fn parse_inner(inner: &str, start: usize, end: usize) -> Result<Reference, Malformed> {
    let bad = |reason: String| Malformed { at: start, reason };
    if inner.is_empty() {
        return Err(bad("an empty placeholder".to_owned()));
    }
    let mut words = inner.split('.');
    let head = words.next().unwrap_or_default();
    let Some(namespace) = Namespace::parse(head) else {
        return Err(bad(format!(
            "`{head}` is not a namespace (trigger, inputs, steps, workspace)"
        )));
    };
    let mut path = Vec::new();
    for word in words {
        if word.is_empty()
            || !word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(bad(format!(
                "`{inner}` is not a path of lower-case words joined by dots"
            )));
        }
        path.push(word.to_owned());
    }
    let least = if namespace == Namespace::Steps { 2 } else { 1 };
    if path.len() < least {
        return Err(bad(match namespace {
            Namespace::Steps => "`steps` takes a step id and an output: `steps.<id>.<output>`",
            _ => "a namespace needs a name after it: `inputs.app`",
        }
        .to_owned()));
    }
    Ok(Reference {
        namespace,
        path,
        start,
        end,
    })
}

/// Whether `text` holds a placeholder (well formed or not), outside `${{ … }}`.
#[must_use]
pub fn has_placeholders(text: &str) -> bool {
    references(text).map_or(true, |found| !found.is_empty())
}

/// `text` with every placeholder and every `${{ … }}` cut out: the literal parts, joined by a
/// space (what the secret check reads).
#[must_use]
pub fn literal_parts(text: &str) -> String {
    let mut out = String::new();
    let mut from = 0;
    while let Some(found) = text[from..].find("{{") {
        let start = from + found;
        let literal_end = if start > 0 && text.as_bytes()[start - 1] == b'$' {
            start - 1
        } else {
            start
        };
        out.push_str(&text[from..literal_end]);
        out.push(' ');
        match text[start + 2..].find("}}") {
            Some(close) => from = start + 2 + close + 2,
            None => return out,
        }
    }
    out.push_str(&text[from..]);
    out
}

/// What a run's placeholders resolve against.
pub trait Scope {
    /// The value `reference` names, or `None`.
    fn lookup(&self, reference: &Reference) -> Option<Value>;
}

/// A [`Scope`] of plain maps: the trigger's fields, the inputs, each settled step's outputs, and
/// the workspace's `id` and `name`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MapScope {
    /// The trigger's fields.
    pub trigger: Map<String, Value>,
    /// The run's inputs (defaults applied).
    pub inputs: Map<String, Value>,
    /// Each settled step's outputs, by step id.
    pub steps: BTreeMap<String, Map<String, Value>>,
    /// `id` and `name`.
    pub workspace: Map<String, Value>,
}

impl Scope for MapScope {
    fn lookup(&self, reference: &Reference) -> Option<Value> {
        let (root, rest) = match reference.namespace {
            Namespace::Trigger => (self.trigger.get(&reference.path[0])?, &reference.path[1..]),
            Namespace::Inputs => (self.inputs.get(&reference.path[0])?, &reference.path[1..]),
            Namespace::Workspace => (
                self.workspace.get(&reference.path[0])?,
                &reference.path[1..],
            ),
            Namespace::Steps => (
                self.steps
                    .get(&reference.path[0])?
                    .get(reference.path.get(1)?)?,
                &reference.path[2..],
            ),
        };
        let mut here = root;
        for word in rest {
            here = here.get(word.as_str())?;
        }
        (!here.is_null()).then(|| here.clone())
    }
}

/// A placeholder the scope could not fill.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Unresolved {
    /// The text is not a valid use of placeholders.
    #[error("{0}")]
    Malformed(#[from] Malformed),
    /// The scope has nothing at this path.
    #[error("{0} has no value")]
    Missing(String),
    /// What the placeholder holds would make variable syntax (`${{ … }}`) the receiving action
    /// expands: text from a trigger or a step must never read a secret.
    #[error("{0} holds `${{{{`, which would read a variable; refused")]
    Unsafe(String),
}

/// How many times `text` opens variable syntax (`${{`).
fn variables_in(text: &str) -> usize {
    text.matches("${{").count()
}

/// Whether any text inside `value` opens variable syntax.
fn holds_variables(value: &Value) -> bool {
    match value {
        Value::String(text) => variables_in(text) > 0,
        Value::Array(items) => items.iter().any(holds_variables),
        Value::Object(map) => map.values().any(holds_variables),
        _ => false,
    }
}

/// `text` with its placeholders filled from `scope`: the referenced value itself when `text` is
/// exactly one placeholder (spaces around it allowed), else the text with each value written in
/// (text as is, numbers and booleans as words, objects and lists as JSON).
///
/// # Errors
/// [`Unresolved`] for a malformed placeholder or one the scope cannot fill.
pub fn resolve_str(text: &str, scope: &dyn Scope) -> Result<Value, Unresolved> {
    if let Some(only) = whole(text) {
        let value = scope
            .lookup(&only)
            .ok_or_else(|| Unresolved::Missing(only.text()))?;
        if holds_variables(&value) {
            return Err(Unresolved::Unsafe(only.text()));
        }
        return Ok(value);
    }
    let found = references(text)?;
    if found.is_empty() {
        return Ok(Value::String(text.to_owned()));
    }
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for reference in &found {
        out.push_str(&text[from..reference.start]);
        let value = scope
            .lookup(reference)
            .ok_or_else(|| Unresolved::Missing(reference.text()))?;
        match value {
            Value::String(s) => out.push_str(&s),
            other => out.push_str(&other.to_string()),
        }
        from = reference.end;
    }
    out.push_str(&text[from..]);
    // A filled value must not open variable syntax, alone or joined to the text around it.
    if variables_in(&out) > variables_in(text) {
        return Err(Unresolved::Unsafe(
            found
                .iter()
                .map(Reference::text)
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    Ok(Value::String(out))
}

/// `value` with every string's placeholders filled from `scope` (object keys are never
/// placeholders).
///
/// # Errors
/// The first [`Unresolved`].
pub fn resolve(value: &Value, scope: &dyn Scope) -> Result<Value, Unresolved> {
    Ok(match value {
        Value::String(text) => resolve_str(text, scope)?,
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| resolve(item, scope))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), resolve(item, scope)?);
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}

/// Calls `visit` with every string inside `value` and its JSON pointer below `path`.
pub fn walk_strings(value: &Value, path: &str, visit: &mut dyn FnMut(&str, &str)) {
    match value {
        Value::String(text) => visit(path, text),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                walk_strings(item, &format!("{path}/{index}"), visit);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let token = key.replace('~', "~0").replace('/', "~1");
                walk_strings(item, &format!("{path}/{token}"), visit);
            }
        }
        _ => {}
    }
}

/// Whether `text` is exactly one placeholder (spaces around it allowed), and which.
#[must_use]
pub fn whole(text: &str) -> Option<Reference> {
    let found = references(text).ok()?;
    let [only] = found.as_slice() else {
        return None;
    };
    let trimmed = text.trim_matches(' ');
    (only.end - only.start == trimmed.len()).then(|| only.clone())
}

#[cfg(test)]
mod tests {
    use super::{MapScope, Namespace, Unresolved, literal_parts, references, resolve, whole};
    use serde_json::{Value, json};

    fn scope() -> MapScope {
        let mut scope = MapScope::default();
        scope.trigger.insert("commit".into(), json!("abc123"));
        scope.inputs.insert("count".into(), json!(3));
        scope.inputs.insert("app".into(), json!("res_1"));
        scope.steps.insert(
            "deploy".into(),
            json!({ "address": "https://a.example", "meta": { "n": 2 } })
                .as_object()
                .unwrap()
                .clone(),
        );
        scope.workspace.insert("id".into(), json!("ws_1"));
        scope
    }

    #[test]
    fn placeholders_are_read_with_their_namespace_and_path() {
        let found = references("deploy {{ trigger.commit }} to {{steps.deploy.address}}").unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].namespace, Namespace::Trigger);
        assert_eq!(found[0].path, vec!["commit".to_owned()]);
        assert_eq!(found[1].dotted(), "steps.deploy.address");
        assert_eq!(found[1].text(), "{{steps.deploy.address}}");
        // The variables' grammar passes through untouched.
        assert_eq!(
            references("${{ secrets.TOKEN }} and ${{x}}").unwrap(),
            [] as [crate::placeholder::Reference; 0]
        );
        assert_eq!(references("${{ a }} {{inputs.app}}").unwrap().len(), 1);
    }

    #[test]
    fn malformed_placeholders_are_refused() {
        for bad in [
            "{{",
            "{{ }}",
            "{{ secrets.x }}",
            "{{ inputs }}",
            "{{ steps.deploy }}",
            "{{ inputs.App }}",
            "{{ inputs..app }}",
            "{{ inputs.app | upper }}",
        ] {
            assert!(references(bad).is_err(), "{bad}");
        }
        // Controls.
        for good in [
            "{{inputs.app}}",
            "{{  workspace.name  }}",
            "no braces",
            "} {",
        ] {
            assert!(references(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn a_whole_placeholder_keeps_its_type_and_text_interpolates() {
        let scope = scope();
        assert_eq!(
            resolve(&json!("{{inputs.count}}"), &scope).unwrap(),
            json!(3)
        );
        assert_eq!(
            resolve(&json!(" {{ inputs.count }} "), &scope).unwrap(),
            json!(3)
        );
        assert_eq!(
            resolve(&json!("n={{inputs.count}} at {{trigger.commit}}"), &scope).unwrap(),
            json!("n=3 at abc123")
        );
        assert_eq!(
            resolve(
                &json!({ "a": ["{{steps.deploy.meta.n}}"], "b": true }),
                &scope
            )
            .unwrap(),
            json!({ "a": [2], "b": true })
        );
        assert!(matches!(
            resolve(&json!("{{steps.check.status}}"), &scope),
            Err(Unresolved::Missing(_))
        ));
        assert_eq!(
            whole("{{inputs.app}}").unwrap().path,
            vec!["app".to_owned()]
        );
        assert!(whole("x {{inputs.app}}").is_none());
    }

    #[test]
    fn a_filled_value_never_opens_variable_syntax() {
        let mut scope = scope();
        scope
            .trigger
            .insert("branch".into(), json!("${{ secrets.DEPLOY_KEY }}"));
        scope.inputs.insert("dollar".into(), json!("$"));
        scope
            .inputs
            .insert("braces".into(), json!("{{ secrets.K }}"));
        scope
            .inputs
            .insert("nested".into(), json!({ "a": ["${{ secrets.K }}"] }));
        for text in [
            "{{trigger.branch}}",
            "deploy {{trigger.branch}} now",
            "{{inputs.dollar}}{{inputs.braces}}",
            "{{inputs.nested}}",
        ] {
            assert!(
                matches!(resolve(&json!(text), &scope), Err(Unresolved::Unsafe(_))),
                "{text}"
            );
        }
        // Controls: variable syntax written in the document itself passes through, and plain
        // values with a `$` or braces fill as usual.
        assert_eq!(
            resolve(
                &json!("${{ secrets.TOKEN }} for {{trigger.commit}}"),
                &scope
            )
            .unwrap(),
            json!("${{ secrets.TOKEN }} for abc123")
        );
        assert_eq!(
            resolve(&json!("{{inputs.dollar}}5"), &scope).unwrap(),
            json!("$5")
        );
        assert_eq!(
            resolve(&json!("x {{inputs.braces}}"), &scope).unwrap(),
            json!("x {{ secrets.K }}")
        );
    }

    #[test]
    fn the_literal_parts_leave_placeholders_out() {
        assert_eq!(
            literal_parts("a {{inputs.app}} b ${{ secrets.K }} c")
                .split_whitespace()
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
    }

    /// The scanner is linear and fast enough for a 256 KiB document (spec H61's goal is 50 ms
    /// in a release build). Timed as a ratio, so a loaded runner or a debug build does not fail
    /// it: eight times the text takes about eight times as long (a quadratic scan would take
    /// sixty-four times), and an absolute bound that a debug build on a busy CI runner holds.
    #[test]
    fn a_256_kib_document_parses_its_placeholders_in_linear_time() {
        // One long string with a placeholder every 32 bytes, as a worst case for the scanner.
        let unit = "text {{steps.deploy.address}} x ";
        // The best of a few runs, so one descheduled run does not count.
        let fastest = |kib: usize| {
            let text: String = unit.repeat(kib * 1024 / unit.len());
            (0..5)
                .map(|_| {
                    let started = std::time::Instant::now();
                    let found = references(&text).unwrap();
                    let elapsed = started.elapsed();
                    assert_eq!(found.len(), kib * 1024 / unit.len());
                    elapsed
                })
                .min()
                .unwrap()
        };
        let small = fastest(32);
        let large = fastest(256);
        assert!(
            large < small * 24 + std::time::Duration::from_millis(5),
            "8x the text took {large:?} against {small:?}: not linear"
        );
        let bound = if cfg!(debug_assertions) { 2_000 } else { 250 };
        assert!(large.as_millis() < bound, "parsing 256 KiB took {large:?}");
        // And as many short strings, each a value of a document.
        let values: Vec<Value> = (0..8_000)
            .map(|i| json!(format!("{{{{inputs.v{}}}}}", i % 30)))
            .collect();
        let started = std::time::Instant::now();
        let mut count = 0;
        for value in &values {
            count += references(value.as_str().unwrap()).unwrap().len();
        }
        assert_eq!(count, 8_000);
        assert!(started.elapsed().as_millis() < bound);
    }
}
