//! The Dockerfile generator (spec 032 / H11 decision 8): a build plan in, a Dockerfile out.
//!
//! Built with `format!` from fixed parts, no template engine: the same plan always gives the
//! same bytes (the build's fingerprint covers them, and the golden corpus pins them). The
//! repository's own commands (install, build, start) go in as they are; a command holding a line
//! break or another control character is refused, so a command cannot add an instruction.
//!
//! Base images are named by tag, one per language and version: the detected version (its major
//! part for Node.js, `major.minor` for Python, Go, Rust, Ruby, PHP and Elixir, as written for
//! Deno) or the default below.

use std::fmt::Write as _;

use crate::analyze::{Analysis, Builder};
use crate::plan::BuildPlan;
use crate::presets::{NotFound, Preset};

/// The generator's revision: it changes whenever the same plan would give other bytes (the
/// golden corpus shows when), so a build's fingerprint moves with it.
pub const REVISION: u32 = 2;

/// The Node.js version a plan without one gets.
pub const DEFAULT_NODE: &str = "22";
/// The Bun version a plan without one gets.
pub const DEFAULT_BUN: &str = "1";
/// The Python version a plan without one gets.
pub const DEFAULT_PYTHON: &str = "3.12";
/// The Go version a plan without one gets.
pub const DEFAULT_GO: &str = "1.23";
/// The image a Go or Rust binary runs in.
pub const GO_RUNTIME: &str = "debian:bookworm-slim";
/// The Rust version a plan without one gets.
pub const DEFAULT_RUST: &str = "1";
/// The Ruby version a plan without one gets.
pub const DEFAULT_RUBY: &str = "3.3";
/// The PHP version a plan without one gets.
pub const DEFAULT_PHP: &str = "8.3";
/// The Elixir version a plan without one gets.
pub const DEFAULT_ELIXIR: &str = "1.17";
/// The Deno version a plan without one gets.
pub const DEFAULT_DENO: &str = "2.1.4";
/// The image a static site's files are served from: `ever-one static` (decision 11), the `static`
/// stage of One's Dockerfile (the image pipeline does not publish it).
pub const STATIC_IMAGE: &str = "ghcr.io/ever-co/ever-one-static:prod";

/// Why a plan gives no Dockerfile, in words a person acts on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GenerateError {
    /// The plan's language has no generator (static files use the `static` strategy).
    #[error(
        "no Dockerfile is written for `{0}`: give the resource a Dockerfile or choose another strategy"
    )]
    Unsupported(String),
    /// The plan has no language.
    #[error("the detector found no language: give the resource a Dockerfile")]
    NoLanguage,
    /// The plan has no start command.
    #[error("the detector found no start command: give one in the build settings")]
    NoStart,
    /// A command holds a line break or another control character.
    #[error("the {0} command holds a line break or another control character")]
    BadCommand(&'static str),
    /// A static site's output directory or path rule is not a plain path inside the repository.
    #[error("the static site's {0} is not a plain path inside the repository")]
    BadPath(&'static str),
}

/// How a static site is served by `ever-one static`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Serving {
    /// The directory the build leaves its files in (`.`: the files as they are).
    pub output: String,
    /// A path that does not exist answers `index.html` (a single-page app); otherwise `404.html`.
    pub spa: bool,
    /// Paths cached for a year besides hashed file names (`/assets/*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub immutable: Vec<String>,
}

/// How `plan` is served as a static site, from its framework's preset (`None`: the plan names no
/// output directory, so it is not one).
#[must_use]
pub fn serving(plan: &BuildPlan, presets: &[Preset]) -> Option<Serving> {
    let output = plan.static_output.clone()?;
    let site = plan
        .framework
        .as_deref()
        .and_then(|id| presets.iter().find(|p| p.id == id))
        .and_then(|p| p.static_site.as_ref());
    Some(Serving {
        output,
        spa: site.and_then(|s| s.not_found.as_ref()) == Some(&NotFound::Spa),
        immutable: site.map(|s| s.immutable.clone()).unwrap_or_default(),
    })
}

/// A relative path of letters, digits and `._-/` (and `*` when `glob`), without `..`.
fn plain_path(path: &str, glob: bool) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c) || (glob && c == '*'))
        && !path.split('/').any(|s| s == "..")
}

/// The Dockerfile of a static site: the files (built by the plan's commands when it has them)
/// copied into [`STATIC_IMAGE`]'s `/srv`.
///
/// # Errors
/// A plan whose build needs a language without a generator, a bad command, or an output
/// directory or path rule that is not a plain path ([`GenerateError`]).
pub fn static_site(plan: &BuildPlan, serving: &Serving) -> Result<String, GenerateError> {
    let output = serving.output.trim_end_matches('/');
    let output = if output.is_empty() { "." } else { output };
    if output.starts_with('/') || !plain_path(output, false) {
        return Err(GenerateError::BadPath("output directory"));
    }
    if serving
        .immutable
        .iter()
        .any(|p| !p.starts_with('/') || !plain_path(p, true))
    {
        return Err(GenerateError::BadPath("immutable path"));
    }
    let install = command("install", plan.install.as_deref())?;
    let build = command("build", plan.build.as_deref())?;
    let mut out = String::new();
    header(&mut out, plan);
    if install.is_none() && build.is_none() {
        let _ = writeln!(out, "FROM {STATIC_IMAGE}");
        let _ = writeln!(out, "COPY {output} /srv");
    } else {
        match plan.language.as_deref() {
            Some("node") => node_stage(&mut out, plan, install, build),
            Some(other) => return Err(GenerateError::Unsupported(other.to_owned())),
            None => return Err(GenerateError::NoLanguage),
        }
        let _ = writeln!(out, "\nFROM {STATIC_IMAGE}");
        let _ = writeln!(out, "COPY --from=build /app/{output} /srv");
    }
    let not_found = if serving.spa { "spa" } else { "page" };
    if serving.immutable.is_empty() {
        let _ = writeln!(out, "ENV EVER_STATIC_NOT_FOUND={not_found}");
    } else {
        let _ = writeln!(
            out,
            "ENV EVER_STATIC_NOT_FOUND={not_found} EVER_STATIC_IMMUTABLE=\"{}\"",
            serving.immutable.join(" ")
        );
    }
    let _ = writeln!(out, "EXPOSE 8080");
    Ok(out)
}

/// The Node.js build stage of a static site (`AS build`, in `/app`).
fn node_stage(out: &mut String, plan: &BuildPlan, install: Option<&str>, build: Option<&str>) {
    let manager = plan.package_manager.as_deref().unwrap_or("npm");
    if manager == "bun" {
        let v = plan
            .versions
            .get("bun")
            .and_then(|v| major_minor(v))
            .unwrap_or_else(|| DEFAULT_BUN.into());
        let _ = writeln!(out, "FROM oven/bun:{v} AS build");
    } else {
        let v = plan
            .versions
            .get("node")
            .and_then(|v| major(v))
            .unwrap_or_else(|| DEFAULT_NODE.into());
        let _ = writeln!(out, "FROM node:{v}-bookworm-slim AS build");
    }
    let _ = writeln!(out, "WORKDIR /app");
    if matches!(manager, "pnpm" | "yarn") {
        let _ = writeln!(out, "RUN corepack enable");
    }
    let _ = writeln!(out, "COPY . .");
    if let Some(install) = install {
        let _ = writeln!(out, "RUN {install}");
    }
    if let Some(build) = build {
        let _ = writeln!(out, "RUN {build}");
    }
}

/// The Dockerfile of an analysis: a static site's when the detector says its files are served
/// ([`static_site`], served as its preset says), otherwise [`dockerfile`].
///
/// # Errors
/// As [`dockerfile`] and [`static_site`].
pub fn for_analysis(analysis: &Analysis, presets: &[Preset]) -> Result<String, GenerateError> {
    if analysis.builder == Some(Builder::Static)
        && let Some(serving) = serving(&analysis.plan, presets)
    {
        return static_site(&analysis.plan, &serving);
    }
    dockerfile(&analysis.plan)
}

fn command<'a>(what: &'static str, c: Option<&'a str>) -> Result<Option<&'a str>, GenerateError> {
    match c.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) if c.chars().any(char::is_control) => Err(GenerateError::BadCommand(what)),
        other => Ok(other),
    }
}

/// `major` (`20.11.1` → `20`, `>=18` → `18`), or `None` when it names none.
fn major(v: &str) -> Option<String> {
    let digits: String = v
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// `major.minor` (`3.12.4` → `3.12`, `1.22` → `1.22`), or `None`.
fn major_minor(v: &str) -> Option<String> {
    let start = v.trim_start_matches(|c: char| !c.is_ascii_digit());
    let mut parts = start.split('.');
    let a: String = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let b: String = parts
        .next()
        .map(|p| p.chars().take_while(char::is_ascii_digit).collect())
        .unwrap_or_default();
    match (a.is_empty(), b.is_empty()) {
        (true, _) => None,
        (false, true) => Some(a),
        (false, false) => Some(format!("{a}.{b}")),
    }
}

/// The exec form of a shell command: `["sh", "-c", "<command>"]`, quoted as JSON.
fn exec_form(command: &str) -> String {
    let quoted = serde_json::to_string(command).unwrap_or_else(|_| "\"\"".into());
    format!("[\"sh\", \"-c\", {quoted}]")
}

fn header(out: &mut String, plan: &BuildPlan) {
    let language = plan.language.as_deref().unwrap_or("app");
    let detail = match (&plan.framework, &plan.package_manager) {
        (Some(f), Some(m)) => format!("{language}, {f}, {m}"),
        (Some(f), None) => format!("{language}, {f}"),
        (None, Some(m)) => format!("{language}, {m}"),
        (None, None) => language.to_owned(),
    };
    let _ = writeln!(out, "# syntax=docker/dockerfile:1");
    let _ = writeln!(
        out,
        "# Written by Ever One from the detected build plan ({detail})."
    );
    let _ = writeln!(
        out,
        "# Eject it into the repository to change it; the build then uses your copy.\n"
    );
}

fn tail(out: &mut String, plan: &BuildPlan, start: &str) {
    if let Some(port) = plan.port {
        let _ = writeln!(out, "ENV PORT={port}");
        let _ = writeln!(out, "EXPOSE {port}");
    }
    let _ = writeln!(out, "CMD {}", exec_form(start));
}

fn node(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let install = command("install", plan.install.as_deref())?;
    let build = command("build", plan.build.as_deref())?;
    let manager = plan.package_manager.as_deref().unwrap_or("npm");
    let mut out = String::new();
    header(&mut out, plan);
    if manager == "bun" {
        let v = plan
            .versions
            .get("bun")
            .and_then(|v| major_minor(v))
            .unwrap_or_else(|| DEFAULT_BUN.into());
        let _ = writeln!(out, "FROM oven/bun:{v}");
    } else {
        let v = plan
            .versions
            .get("node")
            .and_then(|v| major(v))
            .unwrap_or_else(|| DEFAULT_NODE.into());
        let _ = writeln!(out, "FROM node:{v}-bookworm-slim");
    }
    let _ = writeln!(out, "WORKDIR /app");
    if matches!(manager, "pnpm" | "yarn") {
        let _ = writeln!(out, "RUN corepack enable");
    }
    let _ = writeln!(out, "COPY . .");
    if let Some(install) = install {
        let _ = writeln!(out, "RUN {install}");
    }
    if let Some(build) = build {
        let _ = writeln!(out, "RUN {build}");
    }
    let _ = writeln!(out, "ENV NODE_ENV=production");
    tail(&mut out, plan, start);
    Ok(out)
}

fn python(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let install = command("install", plan.install.as_deref())?;
    let build = command("build", plan.build.as_deref())?;
    let v = plan
        .versions
        .get("python")
        .and_then(|v| major_minor(v))
        .unwrap_or_else(|| DEFAULT_PYTHON.into());
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM python:{v}-slim");
    let _ = writeln!(out, "WORKDIR /app");
    let _ = writeln!(out, "ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1");
    if !plan.system_packages.is_empty() {
        let mut packages = plan.system_packages.clone();
        packages.sort();
        packages.dedup();
        if packages.iter().any(|p| {
            !p.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-._".contains(c))
        }) {
            return Err(GenerateError::BadCommand("system package"));
        }
        let _ = writeln!(
            out,
            "RUN apt-get update && apt-get install -y --no-install-recommends {} && rm -rf /var/lib/apt/lists/*",
            packages.join(" ")
        );
    }
    if let Some(manager @ ("poetry" | "uv" | "pipenv")) = plan.package_manager.as_deref() {
        let _ = writeln!(out, "RUN pip install --no-cache-dir {manager}");
        // Each installs into a virtual environment: keep it in /app/.venv and on the path, so
        // the start command finds what was installed.
        let _ = writeln!(
            out,
            "ENV POETRY_VIRTUALENVS_IN_PROJECT=true PIPENV_VENV_IN_PROJECT=1 PATH=/app/.venv/bin:$PATH"
        );
    }
    let _ = writeln!(out, "COPY . .");
    if let Some(install) = install {
        let _ = writeln!(out, "RUN {install}");
    }
    if let Some(build) = build {
        let _ = writeln!(out, "RUN {build}");
    }
    tail(&mut out, plan, start);
    Ok(out)
}

fn go(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let install = command("install", plan.install.as_deref())?;
    let build = command("build", plan.build.as_deref())?;
    let v = plan
        .versions
        .get("go")
        .and_then(|v| major_minor(v))
        .unwrap_or_else(|| DEFAULT_GO.into());
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM golang:{v}-bookworm AS build");
    let _ = writeln!(out, "WORKDIR /src");
    let _ = writeln!(out, "ENV CGO_ENABLED=0");
    let _ = writeln!(out, "COPY . .");
    if let Some(install) = install {
        let _ = writeln!(out, "RUN {install}");
    }
    if let Some(build) = build {
        let _ = writeln!(out, "RUN {build}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "FROM {GO_RUNTIME}");
    let _ = writeln!(out, "WORKDIR /app");
    let _ = writeln!(out, "COPY --from=build /src /app");
    tail(&mut out, plan, start);
    Ok(out)
}

fn version_or(
    plan: &BuildPlan,
    tool: &str,
    read: fn(&str) -> Option<String>,
    default: &str,
) -> String {
    plan.versions
        .get(tool)
        .and_then(|v| read(v))
        .unwrap_or_else(|| default.to_owned())
}

/// The version as written (already a clean version, H62's `clean_version`).
#[allow(
    clippy::unnecessary_wraps,
    reason = "the same shape as the other version readers"
)]
fn exact(v: &str) -> Option<String> {
    Some(v.to_owned())
}

fn steps(out: &mut String, plan: &BuildPlan) -> Result<(), GenerateError> {
    if let Some(install) = command("install", plan.install.as_deref())? {
        let _ = writeln!(out, "RUN {install}");
    }
    if let Some(build) = command("build", plan.build.as_deref())? {
        let _ = writeln!(out, "RUN {build}");
    }
    Ok(())
}

fn system_packages(out: &mut String, plan: &BuildPlan) -> Result<(), GenerateError> {
    if plan.system_packages.is_empty() {
        return Ok(());
    }
    let mut packages = plan.system_packages.clone();
    packages.sort();
    packages.dedup();
    if packages.iter().any(|p| {
        !p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-._".contains(c))
    }) {
        return Err(GenerateError::BadCommand("system package"));
    }
    let _ = writeln!(
        out,
        "RUN apt-get update && apt-get install -y --no-install-recommends {} && rm -rf /var/lib/apt/lists/*",
        packages.join(" ")
    );
    Ok(())
}

fn rust(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let v = version_or(plan, "rust", major_minor, DEFAULT_RUST);
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM rust:{v}-bookworm AS build");
    let _ = writeln!(out, "WORKDIR /src");
    let _ = writeln!(out, "COPY . .");
    steps(&mut out, plan)?;
    let _ = writeln!(out);
    let _ = writeln!(out, "FROM {GO_RUNTIME}");
    let _ = writeln!(out, "WORKDIR /app");
    let _ = writeln!(
        out,
        "COPY --from=build /src/target/release /app/target/release"
    );
    tail(&mut out, plan, start);
    Ok(out)
}

fn ruby(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let v = version_or(plan, "ruby", major_minor, DEFAULT_RUBY);
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM ruby:{v}-slim");
    let _ = writeln!(out, "WORKDIR /app");
    system_packages(&mut out, plan)?;
    let _ = writeln!(
        out,
        "ENV RAILS_ENV=production RACK_ENV=production BUNDLE_WITHOUT=development:test"
    );
    if plan.framework.as_deref() == Some("rails") {
        // Rails compiles its assets without the real secret (7.1 and later).
        let _ = writeln!(out, "ENV SECRET_KEY_BASE_DUMMY=1");
    }
    let _ = writeln!(out, "COPY . .");
    steps(&mut out, plan)?;
    tail(&mut out, plan, start);
    Ok(out)
}

fn php(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let v = version_or(plan, "php", major_minor, DEFAULT_PHP);
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM php:{v}-cli");
    let _ = writeln!(out, "WORKDIR /app");
    let _ = writeln!(
        out,
        "RUN apt-get update && apt-get install -y --no-install-recommends git unzip && rm -rf /var/lib/apt/lists/*"
    );
    let _ = writeln!(
        out,
        "COPY --from=composer:2 /usr/bin/composer /usr/bin/composer"
    );
    let _ = writeln!(out, "COPY . .");
    steps(&mut out, plan)?;
    tail(&mut out, plan, start);
    Ok(out)
}

fn elixir(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let v = version_or(plan, "elixir", major_minor, DEFAULT_ELIXIR);
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM elixir:{v}");
    let _ = writeln!(out, "WORKDIR /app");
    let _ = writeln!(out, "ENV MIX_ENV=prod");
    let _ = writeln!(out, "RUN mix local.hex --force && mix local.rebar --force");
    let _ = writeln!(out, "COPY . .");
    steps(&mut out, plan)?;
    tail(&mut out, plan, start);
    Ok(out)
}

fn deno(plan: &BuildPlan, start: &str) -> Result<String, GenerateError> {
    let v = version_or(plan, "deno", exact, DEFAULT_DENO);
    let mut out = String::new();
    header(&mut out, plan);
    let _ = writeln!(out, "FROM denoland/deno:{v}");
    let _ = writeln!(out, "WORKDIR /app");
    let _ = writeln!(out, "COPY . .");
    steps(&mut out, plan)?;
    tail(&mut out, plan, start);
    Ok(out)
}

/// The Dockerfile of `plan`.
///
/// # Errors
/// A language without a generator, a plan without a start command, a command with a control
/// character ([`GenerateError`]).
pub fn dockerfile(plan: &BuildPlan) -> Result<String, GenerateError> {
    let language = plan.language.as_deref().ok_or(GenerateError::NoLanguage)?;
    let start = command("start", plan.start.as_deref())?.ok_or(GenerateError::NoStart)?;
    match language {
        "node" => node(plan, start),
        "python" => python(plan, start),
        "go" => go(plan, start),
        "rust" => rust(plan, start),
        "ruby" => ruby(plan, start),
        "php" => php(plan, start),
        "elixir" => elixir(plan, start),
        "deno" => deno(plan, start),
        other => Err(GenerateError::Unsupported(other.to_owned())),
    }
}

/// The `.dockerignore` that goes with [`dockerfile`]'s Dockerfile when it is ejected: what never
/// belongs in a build context (Git, local environment files, the language's dependencies and
/// build output).
#[must_use]
pub fn dockerignore(plan: &BuildPlan) -> String {
    let mut lines = vec![".git", ".env", ".env.*", "Dockerfile", ".dockerignore"];
    lines.extend(match plan.language.as_deref() {
        Some("node" | "deno") => &["node_modules", "dist", ".next", "coverage"][..],
        Some("python") => &["__pycache__", "*.pyc", ".venv", "venv"][..],
        Some("rust") => &["target"][..],
        Some("ruby") => &["vendor/bundle", "log", "tmp"][..],
        Some("php") => &["vendor"][..],
        Some("elixir") => &["_build", "deps"][..],
        _ => &[][..],
    });
    let mut out =
        String::from("# Written by Ever One with the Dockerfile; change it as you need.\n");
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{GenerateError, dockerfile, major, major_minor};
    use crate::plan::BuildPlan;

    fn plan(language: &str) -> BuildPlan {
        BuildPlan {
            language: Some(language.into()),
            install: Some("npm ci".into()),
            start: Some("npm start".into()),
            port: Some(3000),
            ..BuildPlan::default()
        }
    }

    #[test]
    fn versions_are_read_to_their_tag() {
        assert_eq!(major("20.11.1").as_deref(), Some("20"));
        assert_eq!(major(">=18 <21").as_deref(), Some("18"));
        assert_eq!(major("lts"), None);
        assert_eq!(major_minor("3.12.4").as_deref(), Some("3.12"));
        assert_eq!(major_minor("go1.22").as_deref(), Some("1.22"));
        assert_eq!(major_minor("3").as_deref(), Some("3"));
    }

    #[test]
    fn the_same_plan_gives_the_same_bytes_and_the_start_runs_in_a_shell() {
        let p = plan("node");
        let a = dockerfile(&p).unwrap();
        assert_eq!(a, dockerfile(&p).unwrap());
        assert!(a.contains("FROM node:22-bookworm-slim\n"), "{a}");
        assert!(a.contains("RUN npm ci\n"));
        assert!(a.contains("EXPOSE 3000\n"));
        assert!(a.ends_with("CMD [\"sh\", \"-c\", \"npm start\"]\n"), "{a}");
    }

    #[test]
    fn a_command_cannot_add_an_instruction() {
        let mut p = plan("node");
        p.build = Some("npm run build\nRUN curl evil".into());
        assert_eq!(dockerfile(&p), Err(GenerateError::BadCommand("build")));
        let mut p = plan("python");
        p.start = Some("gunicorn app:app\rRUN x".into());
        assert_eq!(dockerfile(&p), Err(GenerateError::BadCommand("start")));
        let mut p = plan("python");
        p.system_packages = vec!["libpq-dev; rm -rf /".into()];
        assert_eq!(
            dockerfile(&p),
            Err(GenerateError::BadCommand("system package"))
        );
        // A quote in the start command stays inside the JSON string.
        let mut p = plan("go");
        p.start = Some("./bin/app --name \"x\"".into());
        assert!(
            dockerfile(&p)
                .unwrap()
                .contains(r#"CMD ["sh", "-c", "./bin/app --name \"x\""]"#)
        );
    }

    #[test]
    fn plans_without_what_a_dockerfile_needs_are_refused() {
        let mut p = plan("node");
        p.start = None;
        assert_eq!(dockerfile(&p), Err(GenerateError::NoStart));
        assert_eq!(
            dockerfile(&BuildPlan::default()),
            Err(GenerateError::NoLanguage)
        );
        assert!(matches!(
            dockerfile(&plan("static")),
            Err(GenerateError::Unsupported(_))
        ));
    }

    #[test]
    fn the_dockerignore_leaves_out_git_and_the_languages_own_folders() {
        let plan = |language: &str| BuildPlan {
            language: Some(language.to_owned()),
            ..BuildPlan::default()
        };
        let node = super::dockerignore(&plan("node"));
        assert!(
            node.contains("\n.git\n") && node.contains("\nnode_modules\n"),
            "{node}"
        );
        assert!(super::dockerignore(&plan("rust")).contains("\ntarget\n"));
        assert!(!super::dockerignore(&plan("go")).contains("node_modules"));
    }

    #[test]
    fn a_static_site_is_copied_into_the_static_image() {
        use super::{Serving, static_site};
        let vite = BuildPlan {
            language: Some("node".into()),
            framework: Some("vite".into()),
            package_manager: Some("pnpm".into()),
            install: Some("pnpm install --frozen-lockfile".into()),
            build: Some("pnpm run build".into()),
            static_output: Some("dist".into()),
            ..BuildPlan::default()
        };
        let serving = Serving {
            output: "dist".into(),
            spa: true,
            immutable: vec!["/assets/*".into()],
        };
        let text = static_site(&vite, &serving).unwrap();
        assert!(
            text.contains("FROM node:22-bookworm-slim AS build\nWORKDIR /app\nRUN corepack enable"),
            "{text}"
        );
        assert!(text.contains("RUN pnpm run build\n\nFROM ghcr.io/ever-co/ever-one-static:prod\nCOPY --from=build /app/dist /srv\n"), "{text}");
        assert!(
            text.contains("ENV EVER_STATIC_NOT_FOUND=spa EVER_STATIC_IMMUTABLE=\"/assets/*\"\n"),
            "{text}"
        );
        // Files served as they are: no build stage.
        let html = BuildPlan {
            language: Some("static".into()),
            static_output: Some(".".into()),
            ..BuildPlan::default()
        };
        let plain = Serving {
            output: ".".into(),
            spa: false,
            immutable: vec![],
        };
        let text = static_site(&html, &plain).unwrap();
        assert!(text.contains("FROM ghcr.io/ever-co/ever-one-static:prod\nCOPY . /srv\nENV EVER_STATIC_NOT_FOUND=page\n"), "{text}");
        assert!(!text.contains(" AS build"), "{text}");
        // Paths stay plain and inside the repository.
        for bad in ["../dist", "/etc", "dist; rm", "di st"] {
            let serving = Serving {
                output: bad.into(),
                ..plain.clone()
            };
            assert!(static_site(&html, &serving).is_err(), "{bad}");
        }
        let serving = Serving {
            immutable: vec!["assets/*".into()],
            ..plain.clone()
        };
        assert!(static_site(&html, &serving).is_err());
    }
}
