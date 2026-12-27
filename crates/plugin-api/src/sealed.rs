//! Columns holding values sealed with the installation's key ring, so `ever-one reseal` can
//! re-seal them under the current key and an old key can be retired (security walkthrough §6
//! item 20).

/// One column of sealed values, declared by the plugin that owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealedColumn {
    /// `schema.table`.
    pub table: &'static str,
    /// The column holding the sealed value (`NULL` rows are skipped).
    pub column: &'static str,
    /// The columns that identify a row.
    pub key: &'static [&'static str],
    /// The associated data each value is sealed under, with `{column}` placeholders for the
    /// row's own columns (`"webhooks:{id}"`). It must match what the plugin seals with exactly,
    /// or the value cannot be opened and is left as it is.
    pub aad: &'static str,
    /// Rows written before sealing hold a plain 48-hex token; re-sealing seals those too (and
    /// nothing else that is not sealed).
    pub seals_plain: bool,
}

impl SealedColumn {
    /// The columns the AAD template names, in order of appearance.
    #[must_use]
    pub fn aad_columns(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        let mut rest = self.aad;
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                break;
            };
            let name = &rest[start + 1..start + len];
            if !out.contains(&name) {
                out.push(name);
            }
            rest = &rest[start + len + 1..];
        }
        out
    }

    /// The AAD for one row, from its columns' values (`None` when one is missing).
    #[must_use]
    pub fn aad_for(&self, value_of: impl Fn(&str) -> Option<String>) -> Option<String> {
        // One pass over the template: a value is never read as a template itself.
        let mut out = String::with_capacity(self.aad.len());
        let mut rest = self.aad;
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                break;
            };
            out.push_str(&rest[..start]);
            out.push_str(&value_of(&rest[start + 1..start + len])?);
            rest = &rest[start + len + 1..];
        }
        out.push_str(rest);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::SealedColumn;

    const COLUMN: SealedColumn = SealedColumn {
        table: "p_secrets_ever.secret_values",
        column: "sealed_key",
        key: &["workspace_id", "scope", "environment", "name"],
        aad: "secrets-ever:{workspace_id}/{scope}/{environment}/{name}",
        seals_plain: false,
    };

    #[test]
    fn the_aad_is_filled_from_the_row() {
        assert_eq!(
            COLUMN.aad_columns(),
            ["workspace_id", "scope", "environment", "name"]
        );
        let aad = COLUMN.aad_for(|c| {
            Some(match c {
                "workspace_id" => "ws_1".into(),
                "scope" => "_team".into(),
                "environment" => "production".into(),
                _ => "API_KEY".into(),
            })
        });
        assert_eq!(
            aad.as_deref(),
            Some("secrets-ever:ws_1/_team/production/API_KEY")
        );
        assert_eq!(COLUMN.aad_for(|_| None), None, "a missing column, no AAD");
        let odd = COLUMN.aad_for(|c| {
            Some(if c == "workspace_id" {
                "{name}".into()
            } else {
                "x".into()
            })
        });
        assert_eq!(
            odd.as_deref(),
            Some("secrets-ever:{name}/x/x/x"),
            "a value is never read as a template"
        );
    }
}
