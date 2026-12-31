//! Local hints for an App draft. Never pass the provider configuration itself
//! to a caller. The only paths returned here describe conventional build output.
mod json;
use serde_json::Value;

/// Build information only. No account IDs, script text, endpoint, credential,
/// variable value, role, access policy or provider resource ID is imported.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct WorkerHints {
    /// A JavaScript entry in a dedicated output folder.
    pub entry: Option<String>,
    /// A compatibility date supplied in the project.
    pub date: Option<String>,
    /// Dedicated static assets folder.
    pub assets: Option<String>,
    /// Categories requiring separate application configuration and review.
    pub needs: Vec<&'static str>,
}

fn location(s: &str, module: bool) -> Option<String> {
    let s = s.strip_prefix("./").unwrap_or(s);
    let mut parts = s.split('/');
    let root = parts.next()?;
    if !matches!(
        root,
        "dist" | "build" | "out" | "public" | "assets" | "site" | "worker"
    ) || s.len() > 180
        || parts.any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || part.ends_with('.')
                || !part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
    {
        return None;
    }
    if module && (!s.contains('/') || !(matches!(s.rsplit_once('.'), Some((_, "js" | "mjs"))))) {
        return None;
    }
    Some(s.to_owned())
}

fn date(value: &str) -> bool {
    value.len() == 10
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// Read one TOML or JSON build hint. Unsupported syntax or missing metadata
/// stays unknown. The caller must validate any draft against the App document.
#[must_use]
pub fn read(file: &str, bytes: &[u8]) -> Option<WorkerHints> {
    inspect(file, bytes).map(|(hints, _)| hints)
}

/// Line numbers for the three output hints. A repeated key in different
/// objects is ambiguous for the evidence view. Omit its location.
#[derive(Default)]
pub struct Lines(std::collections::BTreeMap<&'static str, Option<usize>>);

impl Lines {
    fn observe(&mut self, name: &str, line: usize) {
        if let Some(key) = ["main", "compatibility_date", "directory"]
            .into_iter()
            .find(|k| *k == name)
        {
            self.0
                .entry(key)
                .and_modify(|v| *v = None)
                .or_insert(Some(line));
        }
    }

    /// The one-based line number of a unique output hint.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<usize> {
        self.0.get(name).copied().flatten()
    }
}

/// Read worker metadata, retaining locations without returning source text.
#[must_use]
pub fn inspect(file: &str, bytes: &[u8]) -> Option<(WorkerHints, Lines)> {
    if bytes.len() > 256 * 1024 {
        return None;
    }
    let (value, lines) = match file {
        "wrangler.toml" => {
            let src = std::str::from_utf8(bytes).ok()?;
            let mut lines = Lines::default();
            for (i, line) in src.lines().enumerate() {
                if let Some((key, _)) = line.split_once('=') {
                    lines.observe(key.trim(), i + 1);
                }
            }
            (toml::from_str::<Value>(src).ok()?, lines)
        }
        "wrangler.json" | "wrangler.jsonc" => json::read(bytes, file == "wrangler.jsonc")?,
        _ => return None,
    };

    let map = value.as_object()?;
    let entry = value["main"].as_str().and_then(|s| location(s, true));
    let assets = value["assets"]["directory"]
        .as_str()
        .and_then(|s| location(s, false));
    let date = value["compatibility_date"]
        .as_str()
        .filter(|s| date(s))
        .map(str::to_owned);
    let needs = [
        ("d1_databases", "sql"),
        ("kv_namespaces", "keyValue"),
        ("r2_buckets", "files"),
        ("durable_objects", "state"),
        ("queues", "queue"),
        ("services", "app"),
        ("workflows", "steps"),
        ("browser", "browser"),
        ("ai", "model"),
        ("vars", "settings"),
    ]
    .into_iter()
    .filter(|(k, _)| map.contains_key(*k))
    .map(|(_, n)| n)
    .collect();
    Some((
        WorkerHints {
            entry,
            date,
            assets,
            needs,
        },
        lines,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn toml_and_json_retain_output_paths_and_categories_only() {
        let toml = br#"main = "./dist/index.js"
account_id = "private"
compatibility_date = "2026-01-01"
[vars]
PRIVATE = "never print"
[assets]
directory = "public"
[[d1_databases]]
binding = "DB"
database_id = "private"
"#;
        let json=br#"{"main":"dist/index.js","compatibility_date":"2026-01-01","assets":{"directory":"public"},"vars":{"a":1},"d1_databases":[{}]}"#;
        let expected = WorkerHints {
            entry: Some("dist/index.js".into()),
            assets: Some("public".into()),
            date: Some("2026-01-01".into()),
            needs: vec!["sql", "settings"],
        };
        assert_eq!(read("wrangler.toml", toml), Some(expected));
        assert_eq!(read("wrangler.json", json), read("wrangler.toml", toml));
    }
    #[test]
    fn paths_outside_output_and_raw_source_are_never_suggested() {
        for value in [
            "../secret.js",
            "dist/../secret.js",
            "src/index.ts",
            "/root/app.js",
            "dist/.env.js",
            "dist//index.js",
            "dist/evil'file.js",
        ] {
            assert!(location(value, true).is_none());
        }
        assert!(read("wrangler.toml", b"main = [").is_none());
        assert!(read(".env", b"{}").is_none());
    }
}
