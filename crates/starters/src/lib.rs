//! Deterministic built-in App sources and prompts (spec 092).
//! This crate never writes files, launches programs or contacts a provider.
#[cfg(test)]
mod tests;
mod web;

use anyhow::{Result, ensure};
use ever_one_app_document::read_bytes;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

const DOCUMENT: &str = ".works/works.yml";
const STARTER: &str = include_str!("guide/starter.md");
/// Owner and agent responsibilities during local and hosted setup.
pub const SETUP: &str = include_str!("guide/setup.md");

/// Prepare a local preview prompt, without granting the agent any access.
///
/// # Errors
/// Returns an error if the optional idea is too long or contains unexpected characters.
pub fn build_prompt(idea: Option<&str>) -> Result<String> {
    let mut message = include_str!("guide/build.md").to_owned();
    if let Some(idea) = idea {
        let idea = idea.trim();
        ensure!(
            !idea.is_empty()
                && idea.len() <= 300
                && idea
                    .chars()
                    .all(|c| c.is_alphanumeric() || " ,-".contains(c))
                && idea
                    .split_whitespace()
                    .all(|word| word.chars().count() <= 32),
            "provide a short, non-confidential idea in words, without addresses or credentials"
        );
        message.push_str("\nRequested idea\n\n");
        message.push_str(idea);
        message.push('\n');
    }
    Ok(message)
}

/// Bundled offline templates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Template {
    /// Prebuilt HTML and CSS.
    Static,
    /// JavaScript request handler.
    Worker,
    /// A page, worker, SQLite migrations, role checks and an `OpenAPI` operation.
    Web,
}

impl Template {
    /// Templates that ship with this build, in display order.
    pub const ALL: [Self; 3] = [Self::Static, Self::Web, Self::Worker];

    /// Stable identifier for a workspace template session.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Static => "builtin:static",
            Self::Web => "builtin:web",
            Self::Worker => "builtin:worker",
        }
    }
}

/// Portable description of a private built-in starter. Keep both ends of a
/// workspace handoff on the same wire format and compare all six fields.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// App slug, never an arbitrary path.
    pub name: String,
    /// Identity of every path and file in order.
    pub digest: String,
    /// A built-in starter ID.
    pub template_id: String,
    /// Explicitly false for a private template.
    pub public: bool,
    /// Number of files in the rendered tree.
    pub files: usize,
    /// Total size of the rendered file bodies.
    pub bytes: usize,
}

impl Selection {
    /// Render once, before the workspace decision or any local writes.
    ///
    /// # Errors
    /// Invalid names, damaged bundles and oversized projects are refused.
    pub fn private(template: Template, name: &str) -> Result<(Self, Files)> {
        let files = render(template, name, false)?;
        let bytes = files.values().map(Vec::len).sum::<usize>();
        ensure!(
            files.len() <= 2000 && bytes <= 50_000_000,
            "starter exceeds workspace limits"
        );
        Ok((
            Self {
                name: name.to_owned(),
                digest: fingerprint(&files),
                template_id: template.id().to_owned(),
                public: false,
                files: files.len(),
                bytes,
            },
            files,
        ))
    }
}

/// The exact paths and bytes to put in an empty project.
pub type Files = BTreeMap<String, Vec<u8>>;

/// Prepare the document for adopting an existing static site.
///
/// # Errors
/// Rejects an invalid slug or document.
pub fn static_document(name: &str, public: bool) -> Result<String> {
    document(name, public, Template::Static)
}

/// Expand a built-in template without creating any files.
///
/// # Errors
/// Rejects invalid names, unsupported public access or inconsistent embedded content.
pub fn render(template: Template, name: &str, public: bool) -> Result<Files> {
    let text = document(name, public, template)?;
    Ok(match template {
        Template::Static => create_static(name, &text),
        Template::Worker => create_worker(&text),
        Template::Web => web::render(name, &app_title(name))?,
    })
}

/// Pin the ordered filenames and content before offering a starter to its author.
#[must_use]
pub fn fingerprint(files: &Files) -> String {
    let mut sha = Sha256::new();
    sha.update(b"ever-one-starter-v1\0");
    for (name, data) in files {
        sha.update(Sha256::digest(name.as_bytes()));
        sha.update(Sha256::digest(data));
    }
    format!("sha256:{}", hex::encode(sha.finalize()))
}

fn document(name: &str, public: bool, template: Template) -> anyhow::Result<String> {
    ensure!(
        name.len() <= 32
            && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && name
                .bytes()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
            && !name.ends_with('-'),
        "use 1–32 lowercase letters, digits or hyphens, beginning with a letter and ending with a letter or digit"
    );
    ensure!(
        !(template == Template::Web && public),
        "the web starter uses signed people and cannot be made public with this flag"
    );
    let mut text = format!(
        "version: 2\nkind: app\nname: '{name}'\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n      notFound: 404\n"
    );
    if template == Template::Worker {
        text = format!(
            "version: 2\nkind: app\nname: '{name}'\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: worker\n    worker:\n      entry: dist/index.js\n      compatibilityDate: '2026-01-01'\n      nodeCompatibility: false\n"
        );
    }
    if public {
        text.push_str("  access:\n    default: public\n");
    }
    ensure!(
        read_bytes(text.as_bytes()).is_clean(),
        "the name does not pass the app specification"
    );
    Ok(text)
}

fn create_worker(text: &str) -> Files {
    [
        (DOCUMENT, text),
        (
            "dist/index.js",
            r#"export default {
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname === "/health.json") return Response.json({ status: "ok" });
    if (pathname === "/") return Response.json({ message: "Hello from your App" });
    return new Response("Not found", { status: 404 });
  },
};
"#,
        ),
        (
            "README.md",
            "# Worker App\n\nEdit `dist/index.js` and run `ever one dev`. Use a trusted workerd executable in ONE_APP_WORKERD with Bubblewrap on Linux x86-64 or WSL. The local worker has no outbound network. Run `ever one app check` before signing. Keep your private key outside this directory.\n",
        ),
        ("AGENTS.md", STARTER),
        (
            ".gitignore",
            ".ever/\n.env*\n*.der\n*.pem\n*.key\never-app-release.json\n",
        ),
    ].into_iter().map(|(path,body)|(path.to_owned(),body.as_bytes().to_vec())).collect()
}

fn app_title(name: &str) -> String {
    name.split('-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut word = word.to_owned();
            word[0..1].make_ascii_uppercase();
            word
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn create_static(name: &str, text: &str) -> Files {
    let title = app_title(name);
    [
        (DOCUMENT, text),
        (
            "public/index.html",
            &include_str!("static/index.html").replace("{{title}}", &title),
        ),
        ("public/ever-app.css", include_str!("static/ever-app.css")),
        ("public/health.json", "{\"status\":\"ok\"}\n"),
        (
            "README.md",
            &format!(
                "# {title}\n\nEdit public/index.html and open it locally. Run ever-one app check to validate .works/works.yml. Publish only public files under public/. Keep your signing key outside this project. See ever-one app pack --help to sign the release attachment.\n"
            ),
        ),
        ("AGENTS.md", STARTER),
        (
            ".gitignore",
            ".ever/\n.env*\n*.der\n*.pem\n*.key\never-app-release.json\n",
        ),
    ].into_iter().map(|(path,body)|(path.to_owned(),body.as_bytes().to_vec())).collect()
}
