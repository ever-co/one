//! `ever-one app …` (spec 089 / H68, T17): the App document of a checkout, with no server.
//!
//! ```text
//! ever-one app init [--dir <dir>] [--name <name>] [--schema-url <url>]   writes .works/works.yml
//! ever-one app check [<file>] [--json]                                    exit 0 no error, 1 errors
//! ```
//!
//! `init` writes a document of version 2 that passes the check, with the comment line editors read
//! to find the published schema (decision 8) when `--schema-url` or `ONE_URL` says where One is;
//! without either it writes no such line and says so. It never writes over a file. `check` reads a
//! document as One reads a push's: the same reader, limits, codes, places and fixes. It judges
//! the form only; a check against a target needs the platform.

use std::path::PathBuf;
#[cfg(feature = "plugin-app-document")]
use std::{fmt::Write as _, path::Path};

/// What a run prints and how it exits.
pub(crate) struct Outcome {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) code: i32,
}

/// The document has errors.
#[cfg_attr(
    not(feature = "plugin-app-document"),
    allow(dead_code, reason = "only the App document's commands report errors")
)]
pub(crate) const EXIT_ERRORS: i32 = 1;
/// The command could not run (an unreadable file, a file in the way, a bad argument).
pub(crate) const EXIT_ERROR: i32 = 2;

/// Where the document of an app lives in its repository.
const DOCUMENT: &str = ".works/works.yml";

/// `ever-one app …`.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Write `.works/works.yml`: an App document of version 2 that passes the check, with the line
    /// that points editors at the published schema. Never writes over a file (exit 2).
    Init {
        /// The repository's root folder.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// The app's name: lower-case letters, digits and dashes. By default the folder's name,
        /// made so.
        #[arg(long)]
        name: Option<String>,
        /// Where One runs (`https://one.example.com`): the schema line points at its
        /// `/v1/app-document/schema/2.json`. Without it and without `ONE_URL` no line is written.
        #[arg(long, env = "ONE_URL")]
        schema_url: Option<String>,
    },
    /// Check an App document as One checks a push's: every issue with its line, column and code,
    /// and its fix when one is proven. Exits 1 when it has errors (warnings pass).
    Check {
        /// The document (`.works/works.yml` by default).
        #[arg(default_value = DOCUMENT)]
        file: PathBuf,
        /// Print the report as JSON: `{file, hash, version, errors, issues}`.
        #[arg(long)]
        json: bool,
    },
}

/// Runs one `ever-one app` command.
///
/// # Errors
/// An unreadable file, a file in the way or a bad argument (exit 2); a document's errors are an
/// [`Outcome`] (exit 1).
#[cfg(feature = "plugin-app-document")]
pub(crate) fn command(action: Action) -> anyhow::Result<Outcome> {
    match action {
        Action::Init {
            dir,
            name,
            schema_url,
        } => init(&dir, name.as_deref(), schema_url.as_deref()),
        Action::Check { file, json } => check(&file, json),
    }
}

#[cfg(not(feature = "plugin-app-document"))]
pub(crate) fn command(action: Action) -> anyhow::Result<Outcome> {
    let _ = action;
    anyhow::bail!("this build has no App document plugin (cargo feature `plugin-app-document`)")
}

/// A name of lower-case letters, digits and dashes made from `raw`; `app` when nothing is left.
#[cfg(feature = "plugin-app-document")]
fn name_from(raw: &str) -> String {
    let mut name = String::new();
    for c in raw.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            name.push(c);
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = name.trim_matches('-');
    if name.is_empty() {
        "app".to_owned()
    } else {
        name.chars()
            .take(63)
            .collect::<String>()
            .trim_end_matches('-')
            .to_owned()
    }
}

/// The text `init` writes.
#[cfg(feature = "plugin-app-document")]
fn starter(name: &str, schema_url: Option<&str>) -> String {
    let mut text = String::new();
    if let Some(url) = schema_url {
        let _ = writeln!(
            text,
            "# yaml-language-server: $schema={}/v1/app-document/schema/2.json",
            url.trim_end_matches('/')
        );
    }
    // `2048` or `true` is a text in quotes only.
    let plain = ever_one_app_document::read(&format!("name: {name}\n"))
        .value
        .is_some_and(|read| read["name"] == name);
    let quote = if plain { "" } else { "\"" };
    let _ = write!(
        text,
        "# The App document of {name}: how it is built, how it runs and what it needs.\n\
         # `ever-one app check` checks it, as One checks it on each push.\n\
         kind: app\n\
         name: {quote}{name}{quote}\n\
         spec:\n  appSpecVersion: 2\n"
    );
    text
}

#[cfg(feature = "plugin-app-document")]
fn init(dir: &Path, name: Option<&str>, schema_url: Option<&str>) -> anyhow::Result<Outcome> {
    use anyhow::Context as _;

    let schema_url = schema_url.map(str::trim).filter(|url| !url.is_empty());
    if let Some(url) = schema_url
        && !(url.starts_with("https://") || url.starts_with("http://"))
    {
        anyhow::bail!("--schema-url (or ONE_URL) is an http(s) address, not `{url}`");
    }
    let name = if let Some(given) = name {
        let made = name_from(given);
        if made != given {
            anyhow::bail!(
                "--name `{given}`: an app's name is lower-case letters, digits and dashes (`{made}`?)"
            );
        }
        made
    } else {
        let folder =
            std::fs::canonicalize(dir).with_context(|| format!("read {}", dir.display()))?;
        name_from(
            folder
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default(),
        )
    };
    let path = dir.join(DOCUMENT);
    if path.exists() {
        anyhow::bail!(
            "{} exists: `ever-one app init` never writes over it",
            path.display()
        );
    }
    let text = starter(&name, schema_url);
    // What is written passes the check it names.
    let read = ever_one_app_document::read(&text);
    if let Some(issue) = read
        .issues
        .iter()
        .find(|i| i.level == ever_one_app_document::AppIssueLevel::Error)
    {
        anyhow::bail!(
            "the document for `{name}` does not pass the check: {}",
            issue.message
        );
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    // `create_new`: a file written meanwhile is never overwritten either.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()))
        .with_context(|| format!("write {}", path.display()))?;
    let stderr = if schema_url.is_none() {
        "no schema line: set --schema-url or ONE_URL to where One runs, and editors will check \
         the document as you type\n"
            .to_owned()
    } else {
        String::new()
    };
    Ok(Outcome {
        stdout: format!("wrote {} for the app `{name}`", path.display()),
        stderr,
        code: 0,
    })
}

#[cfg(feature = "plugin-app-document")]
fn check(file: &Path, json: bool) -> anyhow::Result<Outcome> {
    use anyhow::Context as _;
    use ever_one_app_document::AppIssueLevel;

    let bytes = std::fs::read(file).with_context(|| format!("read {}", file.display()))?;
    let read = ever_one_app_document::read_bytes(&bytes);
    let errors = read
        .issues
        .iter()
        .filter(|i| i.level == AppIssueLevel::Error)
        .count();
    let mut out = Outcome {
        stdout: String::new(),
        stderr: String::new(),
        code: if errors == 0 { 0 } else { EXIT_ERRORS },
    };
    if json {
        out.stdout = serde_json::to_string_pretty(&serde_json::json!({
            "file": file.display().to_string(),
            "hash": read.hash,
            "version": read.version,
            "errors": errors,
            "issues": read.issues,
        }))?;
        return Ok(out);
    }
    for issue in &read.issues {
        let level = match issue.level {
            AppIssueLevel::Error => "error",
            AppIssueLevel::Warning => "warning",
            AppIssueLevel::Info => "info",
        };
        let _ = writeln!(
            out.stdout,
            "{}:{}:{}: {level} {}: {}",
            file.display(),
            issue.line,
            issue.column,
            issue.code.as_str(),
            issue.message
        );
    }
    let _ = write!(
        out.stdout,
        "{}: {errors} error(s), {} other issue(s)",
        file.display(),
        read.issues.len() - errors
    );
    Ok(out)
}

#[cfg(all(test, feature = "plugin-app-document"))]
mod tests {
    use std::path::PathBuf;

    use super::{Action, DOCUMENT, EXIT_ERRORS, command, name_from, starter};

    /// A fresh, empty folder under the system's temporary directory, named after `name`.
    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir()
            .join(format!("ever-one-app-{nanos}"))
            .join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_name_is_made_of_lower_case_letters_digits_and_dashes() {
        assert_eq!(name_from("My Shop_2"), "my-shop-2");
        assert_eq!(name_from("--shop--"), "shop");
        assert_eq!(name_from("___"), "app");
    }

    #[test]
    fn init_writes_a_document_that_passes_the_check_and_never_writes_over_it() {
        let dir = scratch("My Shop");
        let wrote = command(Action::Init {
            dir: dir.clone(),
            name: None,
            schema_url: Some("https://one.example.com/".into()),
        })
        .unwrap();
        assert_eq!(wrote.code, 0);
        let text = std::fs::read_to_string(dir.join(DOCUMENT)).unwrap();
        assert!(
            text.starts_with(
                "# yaml-language-server: $schema=https://one.example.com/v1/app-document/schema/2.json\n"
            ),
            "{text}"
        );
        assert!(text.contains("\nname: my-shop\n"), "{text}");
        let checked = command(Action::Check {
            file: dir.join(DOCUMENT),
            json: false,
        })
        .unwrap();
        assert_eq!(checked.code, 0, "{}", checked.stdout);
        assert!(
            checked.stdout.contains(": 0 error(s), "),
            "{}",
            checked.stdout
        );

        let again = command(Action::Init {
            dir: dir.clone(),
            name: None,
            schema_url: None,
        });
        assert!(again.is_err(), "never writes over it");
        assert_eq!(std::fs::read_to_string(dir.join(DOCUMENT)).unwrap(), text);
    }

    /// A folder may be called what YAML reads as a number or a truth value.
    #[test]
    fn a_name_that_yaml_reads_as_something_else_is_quoted() {
        for name in ["2048", "1e5", "true", "null", "my-shop"] {
            let text = starter(name, None);
            let read = ever_one_app_document::read(&text);
            assert!(read.is_clean(), "{name}: {:?}", read.issues);
            assert_eq!(read.value.unwrap()["name"], name);
            assert_eq!(text.contains('"'), name != "my-shop", "{text}");
        }
    }

    #[test]
    fn without_a_schema_url_init_writes_no_schema_line_and_says_so() {
        let dir = scratch("shop");
        let wrote = command(Action::Init {
            dir: dir.clone(),
            name: Some("shop".into()),
            schema_url: None,
        })
        .unwrap();
        assert!(
            wrote.stderr.starts_with("no schema line"),
            "{}",
            wrote.stderr
        );
        let text = std::fs::read_to_string(dir.join(DOCUMENT)).unwrap();
        assert!(!text.contains("$schema"), "{text}");
        assert!(
            command(Action::Init {
                dir: scratch("other"),
                name: Some("My Shop".into()),
                schema_url: None,
            })
            .is_err(),
            "a name that is not one is refused"
        );
    }

    #[test]
    fn check_reports_each_issue_at_its_place_and_exits_1_on_errors() {
        let dir = scratch("broken");
        let file = dir.join("works.yml");
        std::fs::write(&file, "kind: app\nname: shop\nspec: [\n").unwrap();
        let text = command(Action::Check {
            file: file.clone(),
            json: false,
        })
        .unwrap();
        assert_eq!(text.code, EXIT_ERRORS);
        assert!(text.stdout.contains("works.yml:"), "{}", text.stdout);
        assert!(
            text.stdout.contains(": error yaml_syntax: "),
            "{}",
            text.stdout
        );
        let json = command(Action::Check {
            file: file.clone(),
            json: true,
        })
        .unwrap();
        assert_eq!(json.code, EXIT_ERRORS);
        let report: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(report["errors"], 1, "{report}");
        assert_eq!(report["issues"][0]["code"], "yaml_syntax", "{report}");
        assert!(report["issues"][0]["line"].as_u64().is_some(), "{report}");
        assert!(
            command(Action::Check {
                file: dir.join("none.yml"),
                json: false,
            })
            .is_err(),
            "an unreadable file is exit 2"
        );
    }
}
