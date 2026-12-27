//! Binding conditions (spec 044 / H23 decision 6): `{"all": [{"attr", "op", "values"}]}`, every
//! clause must hold. Evaluated in memory for a check ([`Condition::matches`]) and compiled to SQL
//! for a list ([`Condition::sql`]); a test holds the two to the same answer.
//!
//! - `attr`: `labels.<key>` (the object's labels), `project.labels.<key>`, `kind`, `env.kind`,
//!   `env.name`, `env.protected` (`"true"` or `"false"`).
//! - `op`: `in` and `not_in` (one to 32 values), `exists` (no values).
//!
//! A label the object does not carry is absent: `in` and `exists` fail, `not_in` holds (as a label
//! selector reads). Any other attribute the object does not have (`env.name` of a project) fails
//! every operator: a condition never widens past what it can see.

use serde::{Deserialize, Serialize};

use ever_one_core::AccessScope;

/// At most this many clauses in one condition.
pub const MAX_CLAUSES: usize = 8;
/// At most this many values in one clause.
pub const MAX_VALUES: usize = 32;

/// A condition: every clause holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// The clauses.
    pub all: Vec<Clause>,
}

/// One clause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clause {
    /// What is compared.
    pub attr: String,
    /// How.
    pub op: Op,
    /// With what (empty for `exists`).
    #[serde(default)]
    pub values: Vec<String>,
}

/// A clause's operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// The value is one of `values`.
    In,
    /// The value is none of `values` (an absent label too).
    NotIn,
    /// The attribute is present.
    Exists,
}

/// What a clause compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attr<'a> {
    Label(&'a str),
    ProjectLabel(&'a str),
    Kind,
    EnvKind,
    EnvName,
    EnvProtected,
}

/// Whether a label key is valid (decision 7): `^[a-z][a-z0-9_.-]{0,62}$`.
#[must_use]
pub fn valid_label_key(key: &str) -> bool {
    let b = key.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'.' | b'-')
        })
}

fn attr(name: &str) -> Option<Attr<'_>> {
    if let Some(key) = name.strip_prefix("project.labels.") {
        return valid_label_key(key).then_some(Attr::ProjectLabel(key));
    }
    if let Some(key) = name.strip_prefix("labels.") {
        return valid_label_key(key).then_some(Attr::Label(key));
    }
    Some(match name {
        "kind" => Attr::Kind,
        "env.kind" => Attr::EnvKind,
        "env.name" => Attr::EnvName,
        "env.protected" => Attr::EnvProtected,
        _ => return None,
    })
}

/// A value bound to a compiled condition's placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlValue {
    /// One text.
    Text(String),
    /// A text array (`= ANY($n)`).
    Texts(Vec<String>),
}

/// The columns a list query offers a condition, by attribute. `None` means the rows do not have
/// it (a list of projects has no `kind`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Columns<'a> {
    /// The project id column (every list has one).
    pub project: &'a str,
    /// The environment id column.
    pub environment: Option<&'a str>,
    /// The resource id column.
    pub resource: Option<&'a str>,
    /// The compute target id column.
    pub target: Option<&'a str>,
    /// The resource kind column.
    pub kind: Option<&'a str>,
    /// The object's labels (`jsonb`).
    pub labels: Option<&'a str>,
    /// The project's labels (`jsonb`).
    pub project_labels: Option<&'a str>,
    /// The environment kind column.
    pub env_kind: Option<&'a str>,
    /// The environment name column.
    pub env_name: Option<&'a str>,
    /// The environment's `protected` column (`boolean`).
    pub env_protected: Option<&'a str>,
}

/// SQL being built: the text and its binds, placeholders numbered from where the caller's end.
#[derive(Debug)]
pub struct Sql {
    /// The clause.
    pub text: String,
    /// The binds, in placeholder order.
    pub binds: Vec<SqlValue>,
    next: usize,
}

impl Sql {
    /// An empty builder whose first placeholder is `$first`.
    #[must_use]
    pub const fn new(first: usize) -> Self {
        Self {
            text: String::new(),
            binds: Vec::new(),
            next: first,
        }
    }

    /// Binds `value` and returns its placeholder.
    pub fn bind(&mut self, value: SqlValue) -> String {
        let placeholder = format!("${}", self.next);
        self.next += 1;
        self.binds.push(value);
        placeholder
    }
}

impl Condition {
    /// Checks the shape: 1–8 clauses, known attributes and keys, values as the operator needs.
    ///
    /// # Errors
    /// The first problem, in words.
    pub fn validate(&self) -> Result<(), String> {
        if self.all.is_empty() || self.all.len() > MAX_CLAUSES {
            return Err(format!("a condition has 1 to {MAX_CLAUSES} clauses"));
        }
        for clause in &self.all {
            let Some(attr) = attr(&clause.attr) else {
                return Err(format!(
                    "`{}` is not an attribute: labels.<key>, project.labels.<key>, kind, env.kind, env.name, env.protected",
                    clause.attr
                ));
            };
            match clause.op {
                Op::Exists if !clause.values.is_empty() => {
                    return Err(format!("`exists` on `{}` takes no values", clause.attr));
                }
                Op::In | Op::NotIn
                    if clause.values.is_empty() || clause.values.len() > MAX_VALUES =>
                {
                    return Err(format!("`{}` takes 1 to {MAX_VALUES} values", clause.attr));
                }
                _ => {}
            }
            if clause.values.iter().any(|v| v.is_empty() || v.len() > 63) {
                return Err("a value is 1 to 63 characters".into());
            }
            if attr == Attr::EnvProtected
                && clause.values.iter().any(|v| v != "true" && v != "false")
            {
                return Err("`env.protected` is compared with \"true\" or \"false\"".into());
            }
        }
        Ok(())
    }

    /// Whether the condition holds for an object at `scope`. An invalid clause never holds.
    #[must_use]
    pub fn matches(&self, scope: &AccessScope) -> bool {
        self.all.iter().all(|clause| clause.matches(scope))
    }

    /// The condition as a SQL boolean over `columns`, its binds appended to `sql`.
    pub fn sql(&self, columns: &Columns<'_>, sql: &mut Sql) -> String {
        let parts: Vec<String> = self.all.iter().map(|c| c.sql(columns, sql)).collect();
        format!("({})", parts.join(" AND "))
    }
}

impl Clause {
    fn matches(&self, scope: &AccessScope) -> bool {
        let Some(attr) = attr(&self.attr) else {
            return false;
        };
        let (value, label) = match attr {
            Attr::Label(key) => (scope.labels.get(key).cloned(), true),
            Attr::ProjectLabel(key) => (scope.project_labels.get(key).cloned(), true),
            Attr::Kind => (scope.kind.clone(), false),
            Attr::EnvKind => (scope.env_kind.clone(), false),
            Attr::EnvName => (scope.env_name.clone(), false),
            Attr::EnvProtected => (scope.env_protected.map(|p| p.to_string()), false),
        };
        match (self.op, value) {
            (Op::Exists, value) => value.is_some(),
            (Op::In, Some(v)) => self.values.contains(&v),
            (Op::NotIn, Some(v)) => !self.values.contains(&v),
            (Op::NotIn, None) => label,
            (Op::In, None) => false,
        }
    }

    fn sql(&self, columns: &Columns<'_>, sql: &mut Sql) -> String {
        let Some(attr) = attr(&self.attr) else {
            return "FALSE".into();
        };
        // (the text value, whether it is a label, its `exists` test)
        let (value, label, exists) = match attr {
            Attr::Label(key) | Attr::ProjectLabel(key) => {
                let column = if matches!(attr, Attr::Label(_)) {
                    columns.labels
                } else {
                    columns.project_labels
                };
                let Some(column) = column else {
                    // The rows carry no labels: every label is absent.
                    return if self.op == Op::NotIn {
                        "TRUE"
                    } else {
                        "FALSE"
                    }
                    .into();
                };
                let key = sql.bind(SqlValue::Text(key.to_owned()));
                (
                    format!("({column} ->> {key})"),
                    true,
                    format!("({column} ->> {key}) IS NOT NULL"),
                )
            }
            other => {
                let column = match other {
                    Attr::Kind => columns.kind,
                    Attr::EnvKind => columns.env_kind,
                    Attr::EnvName => columns.env_name,
                    _ => columns.env_protected,
                };
                let Some(column) = column else {
                    return "FALSE".into();
                };
                let text = if other == Attr::EnvProtected {
                    format!("({column})::text")
                } else {
                    format!("({column})")
                };
                let exists = format!("{text} IS NOT NULL");
                (text, false, exists)
            }
        };
        match self.op {
            Op::Exists => exists,
            Op::In => {
                let values = sql.bind(SqlValue::Texts(self.values.clone()));
                format!("COALESCE({value} = ANY({values}), FALSE)")
            }
            Op::NotIn => {
                let values = sql.bind(SqlValue::Texts(self.values.clone()));
                let absent = if label { "TRUE" } else { "FALSE" };
                format!("COALESCE(NOT ({value} = ANY({values})), {absent})")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_core::AccessScope;
    use serde_json::json;

    use super::{Columns, Condition, Sql, SqlValue};

    fn condition(value: serde_json::Value) -> Condition {
        serde_json::from_value(value).unwrap()
    }

    fn resource(team: Option<&str>, env: &str, protected: bool) -> AccessScope {
        AccessScope {
            project: Some("prj_1".into()),
            environment: Some("env_1".into()),
            resource: Some("res_1".into()),
            kind: Some("app".into()),
            labels: team
                .map(|t| BTreeMap::from([("team".to_owned(), t.to_owned())]))
                .unwrap_or_default(),
            env_name: Some(env.into()),
            env_kind: Some(env.into()),
            env_protected: Some(protected),
            ..AccessScope::default()
        }
    }

    #[test]
    fn clauses_compare_labels_kinds_and_environments() {
        let payments = condition(
            json!({ "all": [{ "attr": "labels.team", "op": "in", "values": ["payments"] }] }),
        );
        assert!(payments.validate().is_ok());
        assert!(payments.matches(&resource(Some("payments"), "staging", false)));
        assert!(!payments.matches(&resource(Some("web"), "staging", false)));
        assert!(!payments.matches(&resource(None, "staging", false)));
        let not_web = condition(
            json!({ "all": [{ "attr": "labels.team", "op": "not_in", "values": ["web"] }] }),
        );
        assert!(
            not_web.matches(&resource(None, "staging", false)),
            "an absent label is not web"
        );
        assert!(!not_web.matches(&resource(Some("web"), "staging", false)));
        let outside_prod = condition(json!({ "all": [
            { "attr": "env.name", "op": "not_in", "values": ["production"] },
            { "attr": "env.protected", "op": "in", "values": ["false"] },
            { "attr": "kind", "op": "exists" }
        ] }));
        assert!(outside_prod.validate().is_ok());
        assert!(outside_prod.matches(&resource(None, "staging", false)));
        assert!(!outside_prod.matches(&resource(None, "production", false)));
        assert!(!outside_prod.matches(&resource(None, "staging", true)));
        assert!(
            !outside_prod.matches(&AccessScope::project("prj_1")),
            "a project has no environment: the clause fails closed"
        );
    }

    #[test]
    fn shapes_are_checked() {
        for bad in [
            json!({ "all": [] }),
            json!({ "all": [{ "attr": "labels.Team", "op": "in", "values": ["x"] }] }),
            json!({ "all": [{ "attr": "owner", "op": "in", "values": ["x"] }] }),
            json!({ "all": [{ "attr": "kind", "op": "exists", "values": ["x"] }] }),
            json!({ "all": [{ "attr": "kind", "op": "in", "values": [] }] }),
            json!({ "all": [{ "attr": "env.protected", "op": "in", "values": ["yes"] }] }),
            json!({ "all": [{ "attr": "kind", "op": "in", "values": [""] }] }),
            json!({ "all": vec![json!({ "attr": "kind", "op": "exists" }); 9] }),
        ] {
            let c: Condition = serde_json::from_value(bad.clone()).unwrap();
            assert!(c.validate().is_err(), "{bad}");
        }
        assert!(
            serde_json::from_value::<Condition>(
                json!({ "all": [{ "attr": "kind", "op": "glob", "values": ["a*"] }] })
            )
            .is_err(),
            "unknown operators are refused when read"
        );
    }

    #[test]
    fn compiles_to_numbered_placeholders() {
        let c = condition(json!({ "all": [
            { "attr": "labels.team", "op": "in", "values": ["payments"] },
            { "attr": "env.protected", "op": "not_in", "values": ["true"] },
            { "attr": "project.labels.tier", "op": "exists" }
        ] }));
        let columns = Columns {
            project: "r.project_id",
            labels: Some("r.labels"),
            env_protected: Some("e.protected"),
            ..Columns::default()
        };
        let mut sql = Sql::new(3);
        let text = c.sql(&columns, &mut sql);
        assert_eq!(
            text,
            concat!(
                "(COALESCE((r.labels ->> $3) = ANY($4), FALSE) AND ",
                "COALESCE(NOT ((e.protected)::text = ANY($5)), FALSE) AND FALSE)"
            ),
            "the rows carry no project labels: `exists` fails"
        );
        assert_eq!(
            sql.binds,
            vec![
                SqlValue::Text("team".into()),
                SqlValue::Texts(vec!["payments".into()]),
                SqlValue::Texts(vec!["true".into()]),
            ]
        );
    }
}
