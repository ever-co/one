//! Reading package manifests: dependency names, scripts and declared versions. Only names and
//! versions are kept; nothing here returns a file's other content.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// The manifests a directory may hold, in the order the detector reads them.
pub const MANIFESTS: &[&str] = &[
    "package.json",
    "pyproject.toml",
    "requirements.txt",
    "Pipfile",
    "go.mod",
    "Cargo.toml",
    "Gemfile",
    "composer.json",
    "mix.exs",
    "deno.json",
];

/// The deepest `[`/`{` nesting a manifest may have before it is parsed.
pub const NESTING_MAX: usize = 64;

/// Whether `text` nests brackets deeper than [`NESTING_MAX`] (brackets inside strings count too:
/// a manifest that deep is refused either way).
#[must_use]
pub fn too_deep(text: &str) -> bool {
    let mut depth: usize = 0;
    for b in text.bytes() {
        match b {
            b'[' | b'{' => {
                depth += 1;
                if depth > NESTING_MAX {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Whether a TOML document nests deeper than [`NESTING_MAX`]: brackets ([`too_deep`]), and also
/// dotted keys and table headers, which nest as brackets do (`a.b.c = 1` is three tables deep)
/// and which the bracket count does not see. The parser has limits of its own; this guard does
/// not lean on them.
#[must_use]
pub fn toml_too_deep(text: &str) -> bool {
    if too_deep(text) {
        return true;
    }
    let mut multiline: Option<&'static str> = None;
    for line in text.lines() {
        let mut rest = line;
        // Inside a multi-line string, the line starts after its end (or is all string).
        if let Some(close) = multiline {
            match rest.find(close) {
                Some(at) => rest = &rest[at + 3..],
                None => continue,
            }
        }
        let (dots, open) = dotted_depth(rest);
        if dots >= NESTING_MAX {
            return true;
        }
        multiline = open;
    }
    false
}

/// The dots of the longest dotted name on a TOML line (outside strings, up to a comment: a
/// table header, a dotted key, a dotted key in an inline table), and the multi-line string the
/// line leaves open, if any.
fn dotted_depth(line: &str) -> (usize, Option<&'static str>) {
    let bytes = line.as_bytes();
    let (mut run, mut most, mut i) = (0_usize, 0_usize, 0_usize);
    while i < bytes.len() {
        let b = bytes[i];
        if bytes[i..].starts_with(b"\"\"\"") || bytes[i..].starts_with(b"'''") {
            let delim = if b == b'"' { "\"\"\"" } else { "'''" };
            match line.get(i + 3..).and_then(|after| after.find(delim)) {
                Some(at) => {
                    i += 3 + at + 3;
                    run = 0;
                    continue;
                }
                None => return (most, Some(delim)),
            }
        }
        match b {
            // A one-line string: a quoted key segment keeps the name going.
            b'"' | b'\'' => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b {
                    if b == b'"' && bytes[j] == b'\\' {
                        j += 1;
                    }
                    j += 1;
                }
                i = j + 1;
                continue;
            }
            b'.' => {
                run += 1;
                most = most.max(run);
            }
            b'#' => break,
            c if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b' ' | b'\t') => {}
            _ => run = 0,
        }
        i += 1;
    }
    (most, None)
}

/// A TOML document as a table; `None` when it is too deep ([`toml_too_deep`]) or not TOML.
#[must_use]
pub fn toml_table(text: &str) -> Option<toml::Table> {
    if toml_too_deep(text) {
        return None;
    }
    text.parse().ok()
}

/// The language a manifest says, for the manifests the detector does not read.
#[must_use]
pub fn language_of(manifest: &str) -> Option<&'static str> {
    Some(match manifest {
        "package.json" => "node",
        "pyproject.toml" | "requirements.txt" | "Pipfile" => "python",
        "go.mod" => "go",
        "Cargo.toml" => "rust",
        "Gemfile" => "ruby",
        "composer.json" => "php",
        "mix.exs" => "elixir",
        "deno.json" => "deno",
        _ => return None,
    })
}

/// The last segment of a path.
#[must_use]
pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A Python package name as the index compares it: lower case, runs of `-`, `_` and `.` as one
/// `-` (PEP 503).
#[must_use]
pub fn normalize_python(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut dash = false;
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !dash {
                out.push('-');
            }
            dash = true;
        } else {
            out.push(c.to_ascii_lowercase());
            dash = false;
        }
    }
    out
}

/// Whether `path` is a Python manifest (its names are compared normalised).
#[must_use]
pub fn is_python(path: &str) -> bool {
    let name = file_name(path);
    name == "pyproject.toml"
        || name == "Pipfile"
        || (name.starts_with("requirements")
            && std::path::Path::new(name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("txt")))
}

/// The leading name of a PEP 508 requirement (`uvicorn[standard]>=0.29` → `uvicorn`).
fn requirement_name(spec: &str) -> Option<String> {
    let name: String = spec
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    (!name.is_empty()).then(|| normalize_python(&name))
}

/// The packages of a `requirements*.txt`: one per line, comments and options (`-r`, `-e`,
/// `--index-url`) left out.
#[must_use]
pub fn requirements(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or_default().trim())
        .filter(|l| !l.is_empty() && !l.starts_with('-'))
        .filter_map(requirement_name)
        .collect()
}

/// What a `pyproject.toml` declares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pyproject {
    /// Dependency names (normalised), of every group.
    pub dependencies: BTreeSet<String>,
    /// `project.requires-python` or Poetry's `python` dependency.
    pub requires_python: Option<String>,
}

fn table_keys(value: Option<&toml::Value>, into: &mut BTreeSet<String>) {
    if let Some(table) = value.and_then(toml::Value::as_table) {
        into.extend(
            table
                .keys()
                .filter(|k| k.as_str() != "python")
                .map(|k| normalize_python(k)),
        );
    }
}

fn requirement_list(value: Option<&toml::Value>, into: &mut BTreeSet<String>) {
    if let Some(list) = value.and_then(toml::Value::as_array) {
        into.extend(
            list.iter()
                .filter_map(toml::Value::as_str)
                .filter_map(requirement_name),
        );
    }
}

/// Reads a `pyproject.toml`; `None` when it is not TOML.
#[must_use]
pub fn pyproject(text: &str) -> Option<Pyproject> {
    let doc = toml_table(text)?;
    let mut out = Pyproject::default();
    let project = doc.get("project");
    requirement_list(
        project.and_then(|p| p.get("dependencies")),
        &mut out.dependencies,
    );
    if let Some(groups) = project
        .and_then(|p| p.get("optional-dependencies"))
        .and_then(toml::Value::as_table)
    {
        for list in groups.values() {
            requirement_list(Some(list), &mut out.dependencies);
        }
    }
    if let Some(groups) = doc.get("dependency-groups").and_then(toml::Value::as_table) {
        for list in groups.values() {
            requirement_list(Some(list), &mut out.dependencies);
        }
    }
    let poetry = doc.get("tool").and_then(|t| t.get("poetry"));
    table_keys(
        poetry.and_then(|p| p.get("dependencies")),
        &mut out.dependencies,
    );
    if let Some(groups) = poetry
        .and_then(|p| p.get("group"))
        .and_then(toml::Value::as_table)
    {
        for group in groups.values() {
            table_keys(group.get("dependencies"), &mut out.dependencies);
        }
    }
    out.requires_python = project
        .and_then(|p| p.get("requires-python"))
        .or_else(|| {
            poetry
                .and_then(|p| p.get("dependencies"))
                .and_then(|d| d.get("python"))
        })
        .and_then(toml::Value::as_str)
        .map(str::to_owned);
    Some(out)
}

/// Reads a `Pipfile`: its packages (normalised) and `requires.python_version`.
#[must_use]
pub fn pipfile(text: &str) -> Option<(BTreeSet<String>, Option<String>)> {
    let doc = toml_table(text)?;
    let mut deps = BTreeSet::new();
    table_keys(doc.get("packages"), &mut deps);
    table_keys(doc.get("dev-packages"), &mut deps);
    let version = doc
        .get("requires")
        .and_then(|r| {
            r.get("python_version")
                .or_else(|| r.get("python_full_version"))
        })
        .and_then(toml::Value::as_str)
        .map(str::to_owned);
    Some((deps, version))
}

/// What a `go.mod` declares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoMod {
    /// The module path.
    pub module: Option<String>,
    /// The `go` directive (`1.22`).
    pub go: Option<String>,
    /// The `toolchain` directive's version (`1.22.3`).
    pub toolchain: Option<String>,
    /// Required module paths.
    pub requires: BTreeSet<String>,
}

/// Reads a `go.mod`.
#[must_use]
pub fn go_mod(text: &str) -> GoMod {
    let mut out = GoMod::default();
    let mut in_require = false;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        if in_require {
            if line.starts_with(')') {
                in_require = false;
            } else if let Some(path) = line.split_whitespace().next() {
                out.requires.insert(path.to_owned());
            }
            continue;
        }
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some("module"), Some(path)) => out.module = Some(path.trim_matches('"').to_owned()),
            (Some("go"), Some(version)) => out.go = Some(version.to_owned()),
            (Some("toolchain"), Some(name)) => {
                out.toolchain = Some(name.trim_start_matches("go").to_owned());
            }
            (Some("require"), Some("(")) => in_require = true,
            (Some("require"), Some(path)) => {
                out.requires.insert(path.to_owned());
            }
            _ => {}
        }
    }
    out
}

/// What a `package.json` declares (names, scripts and versions; nothing else is kept).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageJson {
    /// `scripts`.
    pub scripts: BTreeMap<String, String>,
    /// Names of every kind of dependency.
    pub dependencies: BTreeSet<String>,
    /// `engines.node`.
    pub engines_node: Option<String>,
    /// `packageManager` (`pnpm@9.1.0`).
    pub package_manager: Option<String>,
    /// It declares `workspaces` (a monorepo's root).
    pub workspaces: bool,
    /// `main`.
    pub main: Option<String>,
}

fn object_keys(value: Option<&Value>, into: &mut BTreeSet<String>) {
    if let Some(map) = value.and_then(Value::as_object) {
        into.extend(map.keys().cloned());
    }
}

/// Reads a `package.json`; `None` when it is not a JSON object.
#[must_use]
pub fn package_json(text: &str) -> Option<PackageJson> {
    if too_deep(text) {
        return None;
    }
    let doc: Value = serde_json::from_str(text).ok()?;
    let doc = doc.as_object()?;
    let mut out = PackageJson::default();
    for key in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        object_keys(doc.get(key), &mut out.dependencies);
    }
    if let Some(scripts) = doc.get("scripts").and_then(Value::as_object) {
        out.scripts = scripts
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
            .collect();
    }
    out.engines_node = doc
        .get("engines")
        .and_then(|e| e.get("node"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    out.package_manager = doc
        .get("packageManager")
        .and_then(Value::as_str)
        .map(str::to_owned);
    out.workspaces = doc.get("workspaces").is_some_and(|w| !w.is_null());
    out.main = doc.get("main").and_then(Value::as_str).map(str::to_owned);
    Some(out)
}

/// The dependency names a manifest at `path` declares, as the detector compares them (Python
/// names normalised); `None` for a file that is not a manifest it reads or does not parse.
#[must_use]
pub fn dependencies(path: &str, text: &str) -> Option<BTreeSet<String>> {
    let name = file_name(path);
    match name {
        "package.json" => package_json(text).map(|p| p.dependencies),
        "pyproject.toml" => pyproject(text).map(|p| p.dependencies),
        "Pipfile" => pipfile(text).map(|(deps, _)| deps),
        "go.mod" => Some(go_mod(text).requires),
        "composer.json" | "deno.json" => {
            if too_deep(text) {
                return None;
            }
            let doc: Value = serde_json::from_str(text).ok()?;
            let mut out = BTreeSet::new();
            for key in ["require", "require-dev", "imports"] {
                object_keys(doc.get(key), &mut out);
            }
            Some(out)
        }
        _ if is_python(path) => Some(requirements(text)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        dependencies, go_mod, normalize_python, package_json, pipfile, pyproject, requirements,
    };

    #[test]
    fn python_names_are_normalised_and_options_skipped() {
        let found = requirements(
            "# web\nFastAPI==0.110\nuvicorn[standard]>=0.29 ; python_version>'3.8'\n-r base.txt\n\
             --index-url https://example.com/simple\nzope.interface\npsycopg2_binary\n",
        );
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            ["fastapi", "psycopg2-binary", "uvicorn", "zope-interface"]
        );
        assert_eq!(
            normalize_python("Django__REST.framework"),
            "django-rest-framework"
        );
    }

    #[test]
    fn pyproject_and_pipfile_name_their_dependencies_and_python() {
        let pep621 = pyproject(
            "[project]\nname='x'\nrequires-python='>=3.11'\ndependencies=['Flask>=3', 'gunicorn']\n\
             [project.optional-dependencies]\ndev=['pytest']\n",
        )
        .unwrap();
        assert_eq!(
            pep621.dependencies.into_iter().collect::<Vec<_>>(),
            ["flask", "gunicorn", "pytest"]
        );
        assert_eq!(pep621.requires_python.as_deref(), Some(">=3.11"));
        let poetry = pyproject(
            "[tool.poetry.dependencies]\npython='^3.12'\nDjango='^5'\n[tool.poetry.group.dev.dependencies]\nruff='*'\n",
        )
        .unwrap();
        assert_eq!(
            poetry.dependencies.into_iter().collect::<Vec<_>>(),
            ["django", "ruff"]
        );
        assert_eq!(poetry.requires_python.as_deref(), Some("^3.12"));
        let (deps, version) =
            pipfile("[packages]\nflask='*'\n[requires]\npython_version='3.12'\n").unwrap();
        assert!(deps.contains("flask"));
        assert_eq!(version.as_deref(), Some("3.12"));
        assert!(pyproject("not toml [").is_none());
    }

    /// A manifest nested past any reasonable depth is refused before a parser sees it (one at the
    /// limit is the control).
    #[test]
    fn deep_nesting_is_refused_before_parsing() {
        let deep = format!("a = {}{}\n", "[".repeat(5_000), "]".repeat(5_000));
        assert!(super::too_deep(&deep));
        assert!(pyproject(&deep).is_none());
        let json = format!("{{\"a\":{}{}}}", "[".repeat(5_000), "]".repeat(5_000));
        assert!(package_json(&json).is_none());
        let fine = format!("a = {}{}\n", "[".repeat(10), "]".repeat(10));
        assert!(!super::too_deep(&fine));
        assert!(pyproject(&fine).is_some());
    }

    /// TOML nests through dotted keys and table headers too, which the bracket count does not see.
    /// A hostile file 120,000 levels deep (240 KiB, under the 256 KiB a file may be) is refused
    /// with a bounded answer on a thread with the runtime's stack, never a stack overflow; a key 10
    /// levels deep is the control.
    #[test]
    fn deep_dotted_keys_and_headers_are_refused_before_parsing() {
        let path = vec!["a"; 120_000].join(".");
        let hostile = [
            format!("{path} = 1\n"),
            format!("[{path}]\nx = 1\n"),
            format!("[tools]\n{path} = \"20\"\n"),
        ];
        let answers = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                hostile
                    .iter()
                    .map(|text| {
                        (
                            super::toml_too_deep(text),
                            pyproject(text).is_none(),
                            super::toml_table(text).is_none(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap()
            .join()
            .unwrap();
        for (i, answer) in answers.iter().enumerate() {
            assert_eq!(*answer, (true, true, true), "hostile file {i}");
        }
        let fine = format!("{} = 1\n", ["a"; 10].join("."));
        assert!(!super::toml_too_deep(&fine));
        assert!(pyproject(&fine).is_some());
        assert!(super::toml_table(&fine).is_some());
        // The controls for the scanner: dots inside strings (one-line and multi-line) and in
        // numbers are not names.
        let quoted = format!("url = \"{}\"\n", vec!["x"; 500].join("."));
        assert!(!super::toml_too_deep(&quoted));
        let prose = format!("d = \"\"\"\n{}\n\"\"\"\n", vec!["word"; 500].join(". "));
        assert!(!super::toml_too_deep(&prose));
        assert!(super::toml_table(&prose).is_some());
        let floats = format!("f = [{}]\n", vec!["1.5"; 500].join(", "));
        assert!(!super::toml_too_deep(&floats));
        // A dotted key inside an inline table nests as well.
        assert!(super::toml_too_deep(&format!("x = {{ {path} = 1 }}\n")));
    }

    #[test]
    fn go_mod_names_its_module_version_and_requires() {
        let m = go_mod(
            "module example.com/svc\n\ngo 1.22\ntoolchain go1.22.3\n\nrequire (\n\tgithub.com/lib/pq v1.10.9 // indirect\n)\nrequire golang.org/x/net v0.1.0\n",
        );
        assert_eq!(m.module.as_deref(), Some("example.com/svc"));
        assert_eq!(m.go.as_deref(), Some("1.22"));
        assert_eq!(m.toolchain.as_deref(), Some("1.22.3"));
        assert_eq!(
            m.requires.into_iter().collect::<Vec<_>>(),
            ["github.com/lib/pq", "golang.org/x/net"]
        );
    }

    #[test]
    fn package_json_keeps_names_scripts_and_versions_only() {
        let p = package_json(
            r#"{"name":"x","main":"server.js","packageManager":"pnpm@9.1.0","workspaces":["a/*"],
               "engines":{"node":">=20"},"scripts":{"start":"node server.js"},
               "dependencies":{"express":"^4"},"devDependencies":{"vite":"^5"}}"#,
        )
        .unwrap();
        assert!(p.dependencies.contains("express") && p.dependencies.contains("vite"));
        assert_eq!(p.scripts["start"], "node server.js");
        assert_eq!(p.engines_node.as_deref(), Some(">=20"));
        assert_eq!(p.package_manager.as_deref(), Some("pnpm@9.1.0"));
        assert!(p.workspaces);
        assert_eq!(p.main.as_deref(), Some("server.js"));
        assert!(package_json("[1]").is_none());
        assert!(
            dependencies("apps/web/package.json", r#"{"dependencies":{"next":"15"}}"#)
                .unwrap()
                .contains("next")
        );
        assert!(
            dependencies("requirements-dev.txt", "Pytest\n")
                .unwrap()
                .contains("pytest")
        );
        assert!(dependencies("README.md", "x").is_none());
    }
}
