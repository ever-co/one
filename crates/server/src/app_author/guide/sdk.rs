//! Read the installed package as data. Never load JavaScript, invoke a package
//! manager or follow a link outside the project's installed dependencies.
use super::{SPEC_LIMIT, check_links, present, read_file};
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const NAME: &str = "@ever-co/app-sdk";
const ENTRY: &str = "authoring.md";
const LINKS: &str = "node_modules/@ever-co/app-sdk/agents/";

pub(super) struct Installed {
    pub(super) version: String,
    dir: PathBuf,
    entry: String,
}

#[derive(Deserialize)]
struct Metadata {
    name: String,
    version: String,
}

fn simple(name: &str) -> bool {
    name.strip_suffix(".md").is_some_and(|stem| {
        !stem.is_empty()
            && stem.len() <= 64
            && stem
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    })
}

fn text(dir: &Path, file: &str) -> Result<String> {
    ensure!(simple(file), "expected an SDK guide topic");
    let text = String::from_utf8(read_file(&dir.join(file), SPEC_LIMIT)?)?;
    ensure!(
        !text.trim().is_empty()
            && text
                .chars()
                .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')),
        "expected plain SDK guidance"
    );
    Ok(text)
}

impl Installed {
    pub(super) fn find(root: &Path) -> Result<Option<Self>> {
        let modules = root.join("node_modules");
        for folder in [&modules, &modules.join("@ever-co")] {
            if !present(folder)? {
                return Ok(None);
            }
            ensure!(
                folder.symlink_metadata()?.is_dir(),
                "expected a local node_modules directory"
            );
        }
        let path = modules.join(NAME);
        if !present(&path)? {
            return Ok(None);
        }
        // pnpm can link the package to its local store. A workspace link
        // outside this node_modules is outside the offline reader's scope.
        let package = path.canonicalize().context("missing installed App SDK")?;
        ensure!(
            package.starts_with(&modules) && package.ends_with(NAME),
            "expected a local installed App SDK"
        );
        let meta: Metadata =
            serde_json::from_slice(&read_file(&package.join("package.json"), SPEC_LIMIT)?)?;
        ensure!(
            meta.name == NAME
                && !meta.version.is_empty()
                && meta.version.len() <= 80
                && meta
                    .version
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c)),
            "invalid App SDK metadata"
        );
        let dir = package.join("agents");
        ensure!(
            dir.symlink_metadata().is_ok_and(|m| m.is_dir()),
            "the installed App SDK has no agents directory"
        );
        let entry = text(&dir, ENTRY)?;
        let header = format!("<!-- {NAME} {} -->", meta.version);
        ensure!(
            entry.lines().next() == Some(header.as_str()),
            "the SDK guide version differs from the installed SDK"
        );
        Ok(Some(Self {
            version: meta.version,
            dir,
            entry,
        }))
    }

    pub(super) fn show(&self, topic: Option<&str>) -> Result<String> {
        match topic {
            Some(name) => text(&self.dir, &format!("{name}.md")),
            None => Ok(self.entry.clone()),
        }
    }

    pub(super) fn check(&self) -> Result<usize> {
        let mut files = std::collections::BTreeSet::new();
        let mut queue = vec![ENTRY.to_owned()];
        while let Some(file) = queue.pop() {
            if !files.insert(file.clone()) {
                continue;
            }
            ensure!(files.len() <= 64, "too many SDK guide topics");
            let body = text(&self.dir, &file)?;
            check_links(&body, |target| {
                ensure!(
                    simple(target),
                    "SDK guide links must be sibling Markdown files"
                );
                ensure!(queue.len() < 1024, "too many SDK guide links");
                queue.push(target.to_owned());
                Ok(())
            })
            .with_context(|| format!("check SDK topic {file}"))?;
        }
        Ok(files.len())
    }

    pub(super) fn linked(&self, target: &str) -> Result<bool> {
        if let Some(topic) = target.strip_prefix(LINKS) {
            text(&self.dir, topic)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
