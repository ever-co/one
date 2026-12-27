//! Conditions: what an `if` step evaluates (plan §3).
//!
//! A condition is data: `{ "all": [ … ] }`, `{ "any": [ … ] }`, `{ "not": … }`, or a comparison
//! `{ "left": "{{steps.check.status}}", "op": "eq", "right": 200 }`. `left` and `right` are
//! values whose strings may hold placeholders; `right` is absent for `exists`.
//!
//! Comparing values of different kinds is an **error**, never `false`: a check that compares a
//! status code with the text `"200"` would otherwise quietly take the other branch.
//!
//! | Op | Left and right | True when |
//! |---|---|---|
//! | `eq`, `ne` | the same kind | equal, not equal (numbers by value) |
//! | `lt`, `le`, `gt`, `ge` | two numbers, or two texts | ordered (texts by their bytes) |
//! | `contains` | text and text, or a list and anything | the text holds it, the list has it |
//! | `matches` | text and a glob text | the glob (`*`, `?`) matches the whole text |
//! | `exists` | anything, no `right` | the left placeholder resolves to a value that is not `null` |

use serde_json::{Map, Value};

use crate::placeholder::{Scope, Unresolved, resolve};

/// The deepest a condition may nest.
pub const MAX_DEPTH: usize = 8;
/// The most comparisons one condition holds.
pub const MAX_CLAUSES: usize = 32;

/// A condition tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// Every one holds (an empty list holds).
    All(Vec<Condition>),
    /// At least one holds (an empty list does not).
    Any(Vec<Condition>),
    /// It does not hold.
    Not(Box<Condition>),
    /// A comparison.
    Compare {
        /// The value on the left (a placeholder, usually).
        left: Value,
        /// The comparison.
        op: Op,
        /// The value on the right; `None` for [`Op::Exists`].
        right: Option<Value>,
    },
}

/// A comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
    /// Less than.
    Lt,
    /// Less than or equal.
    Le,
    /// Greater than.
    Gt,
    /// Greater than or equal.
    Ge,
    /// The text holds the text; the list has the value.
    Contains,
    /// The glob matches the whole text.
    Matches,
    /// The left value resolves and is not `null`.
    Exists,
}

impl Op {
    /// The id on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
            Self::Contains => "contains",
            Self::Matches => "matches",
            Self::Exists => "exists",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "eq" => Self::Eq,
            "ne" => Self::Ne,
            "lt" => Self::Lt,
            "le" => Self::Le,
            "gt" => Self::Gt,
            "ge" => Self::Ge,
            "contains" => Self::Contains,
            "matches" => Self::Matches,
            "exists" => Self::Exists,
            _ => return None,
        })
    }
}

/// Why a condition cannot be read or evaluated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConditionError {
    /// It is not a condition (path below the condition, then what is wrong).
    #[error("{0}: {1}")]
    Shape(String, String),
    /// A placeholder it reads has no value.
    #[error(transparent)]
    Unresolved(#[from] Unresolved),
    /// The two sides cannot be compared this way.
    #[error("cannot {op} {left} with {right}")]
    Mismatch {
        /// The comparison.
        op: &'static str,
        /// The left value's kind.
        left: &'static str,
        /// The right value's kind.
        right: &'static str,
    },
}

fn shape(path: &str, why: impl Into<String>) -> ConditionError {
    ConditionError::Shape(
        if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        },
        why.into(),
    )
}

impl Condition {
    /// Reads a condition.
    ///
    /// # Errors
    /// [`ConditionError::Shape`] with the path of the first part that is not a condition.
    pub fn parse(value: &Value) -> Result<Self, ConditionError> {
        let mut clauses = 0;
        Self::parse_at(value, "", 0, &mut clauses)
    }

    fn parse_at(
        value: &Value,
        path: &str,
        depth: usize,
        clauses: &mut usize,
    ) -> Result<Self, ConditionError> {
        if depth > MAX_DEPTH {
            return Err(shape(path, format!("nests deeper than {MAX_DEPTH}")));
        }
        let Some(map) = value.as_object() else {
            return Err(shape(path, "a condition is an object"));
        };
        let list = |key: &str, map: &Map<String, Value>, clauses: &mut usize| {
            let Some(Value::Array(items)) = map.get(key) else {
                return Err(shape(&format!("{path}/{key}"), "a list of conditions"));
            };
            items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    Self::parse_at(item, &format!("{path}/{key}/{i}"), depth + 1, clauses)
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let keys: Vec<&str> = map.keys().map(String::as_str).collect();
        match keys.as_slice() {
            ["all"] => Ok(Self::All(list("all", map, clauses)?)),
            ["any"] => Ok(Self::Any(list("any", map, clauses)?)),
            ["not"] => Ok(Self::Not(Box::new(Self::parse_at(
                &map["not"],
                &format!("{path}/not"),
                depth + 1,
                clauses,
            )?))),
            _ => {
                for key in &keys {
                    if !["left", "op", "right"].contains(key) {
                        return Err(shape(
                            &format!("{path}/{key}"),
                            "a condition is all, any, not, or left/op/right",
                        ));
                    }
                }
                *clauses += 1;
                if *clauses > MAX_CLAUSES {
                    return Err(shape(path, format!("more than {MAX_CLAUSES} comparisons")));
                }
                let left = map
                    .get("left")
                    .cloned()
                    .ok_or_else(|| shape(path, "a comparison has a `left`"))?;
                let op = map
                    .get("op")
                    .and_then(Value::as_str)
                    .and_then(Op::parse)
                    .ok_or_else(|| {
                        shape(
                            &format!("{path}/op"),
                            "`op` is one of eq, ne, lt, le, gt, ge, contains, matches, exists",
                        )
                    })?;
                let right = map.get("right").cloned();
                match (op, &right) {
                    (Op::Exists, Some(_)) => {
                        Err(shape(&format!("{path}/right"), "`exists` takes no `right`"))
                    }
                    (_, None) if op != Op::Exists => {
                        Err(shape(path, "this comparison needs a `right`"))
                    }
                    _ => Ok(Self::Compare { left, op, right }),
                }
            }
        }
    }

    /// The condition as data (what [`Condition::parse`] reads).
    #[must_use]
    pub fn to_value(&self) -> Value {
        match self {
            Self::All(items) => {
                serde_json::json!({ "all": items.iter().map(Self::to_value).collect::<Vec<_>>() })
            }
            Self::Any(items) => {
                serde_json::json!({ "any": items.iter().map(Self::to_value).collect::<Vec<_>>() })
            }
            Self::Not(inner) => serde_json::json!({ "not": inner.to_value() }),
            Self::Compare { left, op, right } => {
                let mut map = Map::new();
                map.insert("left".into(), left.clone());
                map.insert("op".into(), Value::String(op.as_str().to_owned()));
                if let Some(right) = right {
                    map.insert("right".into(), right.clone());
                }
                Value::Object(map)
            }
        }
    }

    /// Evaluates the condition against `scope`.
    ///
    /// # Errors
    /// [`ConditionError::Unresolved`] for a placeholder with no value (except under `exists`);
    /// [`ConditionError::Mismatch`] for sides that cannot be compared.
    pub fn eval(&self, scope: &dyn Scope) -> Result<bool, ConditionError> {
        match self {
            Self::All(items) => {
                for item in items {
                    if !item.eval(scope)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Any(items) => {
                for item in items {
                    if item.eval(scope)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Not(inner) => Ok(!inner.eval(scope)?),
            Self::Compare { left, op, right } => {
                if *op == Op::Exists {
                    return Ok(match resolve(left, scope) {
                        Ok(value) => !value.is_null(),
                        Err(Unresolved::Missing(_)) => false,
                        Err(e) => return Err(e.into()),
                    });
                }
                let left = resolve(left, scope)?;
                let right = resolve(right.as_ref().unwrap_or(&Value::Null), scope)?;
                compare(*op, &left, &right)
            }
        }
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

fn mismatch(op: Op, left: &Value, right: &Value) -> ConditionError {
    ConditionError::Mismatch {
        op: op.as_str(),
        left: kind(left),
        right: kind(right),
    }
}

/// Compares two resolved values.
///
/// # Errors
/// [`ConditionError::Mismatch`] when the kinds do not fit the comparison.
pub fn compare(op: Op, left: &Value, right: &Value) -> Result<bool, ConditionError> {
    match op {
        Op::Eq | Op::Ne => {
            if kind(left) != kind(right) {
                return Err(mismatch(op, left, right));
            }
            // Documents hold integers only, so equal numbers have equal representations.
            let equal = left == right;
            Ok(if op == Op::Eq { equal } else { !equal })
        }
        Op::Lt | Op::Le | Op::Gt | Op::Ge => {
            let ordering = match (left, right) {
                (Value::Number(a), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
                    (Some(a), Some(b)) => a.cmp(&b),
                    _ => a
                        .as_f64()
                        .partial_cmp(&b.as_f64())
                        .ok_or_else(|| mismatch(op, left, right))?,
                },
                (Value::String(a), Value::String(b)) => a.as_bytes().cmp(b.as_bytes()),
                _ => return Err(mismatch(op, left, right)),
            };
            Ok(match op {
                Op::Lt => ordering.is_lt(),
                Op::Le => ordering.is_le(),
                Op::Gt => ordering.is_gt(),
                _ => ordering.is_ge(),
            })
        }
        Op::Contains => match (left, right) {
            (Value::String(a), Value::String(b)) => Ok(a.contains(b.as_str())),
            (Value::Array(items), needle) => Ok(items.contains(needle)),
            _ => Err(mismatch(op, left, right)),
        },
        Op::Matches => match (left, right) {
            (Value::String(text), Value::String(pattern)) => Ok(glob_match(pattern, text)),
            _ => Err(mismatch(op, left, right)),
        },
        Op::Exists => Ok(!left.is_null()),
    }
}

/// Whether the glob `pattern` matches the whole of `text`: `*` is any run of characters (none
/// too), `?` exactly one; everything else matches itself.
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::{Condition, ConditionError, Op, compare, glob_match};
    use crate::placeholder::MapScope;
    use serde_json::{Value, json};

    fn scope() -> MapScope {
        let mut scope = MapScope::default();
        scope.inputs.insert("n".into(), json!(5));
        scope.inputs.insert("branch".into(), json!("release/2026"));
        scope.inputs.insert("tags".into(), json!(["a", "b"]));
        scope
    }

    fn eval(condition: &Value) -> Result<bool, ConditionError> {
        Condition::parse(condition).unwrap().eval(&scope())
    }

    #[test]
    fn each_operator_has_its_truth_table() {
        let cases: &[(Op, Value, Value, bool)] = &[
            (Op::Eq, json!(5), json!(5), true),
            (Op::Eq, json!(5), json!(6), false),
            (Op::Eq, json!("a"), json!("a"), true),
            (Op::Ne, json!(5), json!(6), true),
            (Op::Ne, json!(true), json!(true), false),
            (Op::Lt, json!(1), json!(2), true),
            (Op::Lt, json!(2), json!(2), false),
            (Op::Le, json!(2), json!(2), true),
            (Op::Le, json!(3), json!(2), false),
            (Op::Gt, json!(3), json!(2), true),
            (Op::Gt, json!(2), json!(2), false),
            (Op::Ge, json!(2), json!(2), true),
            (Op::Ge, json!(1), json!(2), false),
            (Op::Lt, json!("a"), json!("b"), true),
            (Op::Gt, json!("a"), json!("b"), false),
            (Op::Contains, json!("release/2026"), json!("2026"), true),
            (Op::Contains, json!("release"), json!("main"), false),
            (Op::Contains, json!(["a", "b"]), json!("b"), true),
            (Op::Contains, json!(["a", "b"]), json!("c"), false),
            (Op::Matches, json!("release/2026"), json!("release/*"), true),
            (Op::Matches, json!("main"), json!("release/*"), false),
            (Op::Exists, json!(1), Value::Null, true),
        ];
        for (op, left, right, expected) in cases {
            assert_eq!(
                compare(*op, left, right).unwrap(),
                *expected,
                "{left} {} {right}",
                op.as_str()
            );
        }
    }

    #[test]
    fn comparing_a_number_with_text_is_an_error_never_false() {
        for op in [Op::Eq, Op::Ne, Op::Lt, Op::Le, Op::Gt, Op::Ge] {
            assert!(
                matches!(
                    compare(op, &json!(200), &json!("200")),
                    Err(ConditionError::Mismatch { .. })
                ),
                "{}",
                op.as_str()
            );
        }
        assert!(compare(Op::Contains, &json!(5), &json!("5")).is_err());
        assert!(compare(Op::Matches, &json!(5), &json!("*")).is_err());
        // Control: the same comparison with matching kinds answers.
        assert!(compare(Op::Eq, &json!(200), &json!(200)).unwrap());
    }

    #[test]
    fn trees_combine_and_placeholders_resolve() {
        assert!(eval(&json!({ "left": "{{inputs.n}}", "op": "gt", "right": 3 })).unwrap());
        assert!(
            eval(&json!({ "all": [
            { "left": "{{inputs.n}}", "op": "le", "right": 5 },
            { "left": "{{inputs.branch}}", "op": "matches", "right": "release/*" } ] }))
            .unwrap()
        );
        assert!(
            eval(&json!({ "any": [
            { "left": "{{inputs.n}}", "op": "eq", "right": 1 },
            { "not": { "left": "{{inputs.tags}}", "op": "contains", "right": "z" } } ] }))
            .unwrap()
        );
        assert!(eval(&json!({ "all": [] })).unwrap());
        assert!(!eval(&json!({ "any": [] })).unwrap());
        // `exists` answers false for a missing value; any other comparison is an error.
        assert!(!eval(&json!({ "left": "{{inputs.missing}}", "op": "exists" })).unwrap());
        assert!(eval(&json!({ "left": "{{inputs.n}}", "op": "exists" })).unwrap());
        assert!(matches!(
            eval(&json!({ "left": "{{inputs.missing}}", "op": "eq", "right": 1 })),
            Err(ConditionError::Unresolved(_))
        ));
    }

    #[test]
    fn malformed_conditions_are_refused_with_a_path() {
        for (bad, path) in [
            (json!([]), "/"),
            (json!({ "all": {} }), "/all"),
            (json!({ "left": 1, "op": "near", "right": 2 }), "/op"),
            (json!({ "left": 1, "op": "eq" }), "/"),
            (json!({ "left": 1, "op": "exists", "right": 2 }), "/right"),
            (
                json!({ "all": [{ "left": 1, "op": "eq", "right": 1, "extra": 0 }] }),
                "/all/0/extra",
            ),
        ] {
            match Condition::parse(&bad) {
                Err(ConditionError::Shape(at, _)) => assert_eq!(at, path, "{bad}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
        let deep = (0..10).fold(
            json!({ "left": 1, "op": "eq", "right": 1 }),
            |c, _| json!({ "not": c }),
        );
        assert!(Condition::parse(&deep).is_err());
        // Control: what parses writes back to the same data.
        let good = json!({ "any": [{ "left": "{{inputs.n}}", "op": "exists" }, { "not": { "left": 1, "op": "lt", "right": 2 } }] });
        assert_eq!(Condition::parse(&good).unwrap().to_value(), good);
    }

    #[test]
    fn globs_match_the_whole_text() {
        assert!(glob_match("*", ""));
        assert!(glob_match("a*c", "abbbc"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "abbc"));
        assert!(!glob_match("main", "main2"));
        assert!(glob_match("*-*-*", "a-b-c"));
        assert!(!glob_match("*.rs", "lib.rs.bak"));
    }
}
