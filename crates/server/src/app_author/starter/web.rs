//! Copy only the reviewed starter files. No package manager, remote lookups
//! or template code run during creation, including in an empty existing folder.
use super::{DOCUMENT, Path, create_file, fs, read_bytes};
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::io::Read as _;

const PAYLOAD: &[u8] = include_bytes!("web/web.tar.zst");
const RECORD: &str = include_str!("web/web.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    modules: String,
    sha256: String,
    files: BTreeMap<String, String>,
}

fn unpack(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut record: Manifest = serde_json::from_str(RECORD)?;
    ensure!(
        record.modules.len() == 40
            && bytes.len() <= 280_000
            && hex::encode(Sha256::digest(bytes)) == record.sha256,
        "invalid embedded starter"
    );
    let stream = ruzstd::decoding::StreamingDecoder::new(bytes)
        .map_err(|_| anyhow::anyhow!("could not read web starter"))?;
    let mut archive = tar::Archive::new(stream.take(2 * 1024 * 1024));
    let mut output = BTreeMap::new();
    for file in archive.entries()? {
        let mut file = file?;
        ensure!(
            file.header().entry_type().is_file() && file.size() <= 262_144,
            "invalid starter entry"
        );
        let path = String::from_utf8(file.path_bytes().into_owned())?;
        ensure!(
            path.split('/').all(|part| !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))),
            "invalid starter path"
        );
        let hash = record
            .files
            .remove(&path)
            .context("unlisted or repeated starter file")?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        ensure!(
            hex::encode(Sha256::digest(&data)) == hash,
            "damaged starter file"
        );
        output.insert(path, data);
    }
    ensure!(
        record.files.is_empty() && output.contains_key(DOCUMENT),
        "incomplete web starter"
    );
    Ok(output)
}

fn replace(files: &mut BTreeMap<String, Vec<u8>>, path: &str, old: &str, new: &str) -> Result<()> {
    let blob = files.get_mut(path).context("missing starter file")?;
    let text = std::str::from_utf8(blob)?;
    ensure!(text.matches(old).count() == 1, "unexpected starter value");
    *blob = text.replace(old, new).into_bytes();
    Ok(())
}

pub(super) fn write(dir: &Path, name: &str, title: &str) -> Result<Vec<String>> {
    let mut files = unpack(PAYLOAD)?;
    replace(
        &mut files,
        DOCUMENT,
        "name: 'field-notes'",
        &format!("name: '{name}'"),
    )?;
    replace(
        &mut files,
        "package.json",
        r#""name": "ever-starter-web""#,
        &format!(r#""name": "{name}""#),
    )?;
    replace(
        &mut files,
        "openapi.yml",
        "title: Field notes",
        &format!("title: '{title}'"),
    )?;
    replace(
        &mut files,
        "README.md",
        "# Field notes",
        &format!("# {title}"),
    )?;
    for path in ["index.html", "public/index.html"] {
        replace(
            &mut files,
            path,
            "<title>Field notes</title>",
            &format!("<title>{title}</title>"),
        )?;
    }
    ensure!(
        files
            .get(DOCUMENT)
            .is_some_and(|doc| read_bytes(doc).is_clean()),
        "invalid web starter document"
    );
    let mut folders = std::collections::BTreeSet::new();
    for (path, data) in &files {
        if let Some((folder, _)) = path.split_once('/')
            && folder != ".works"
            && folders.insert(folder)
        {
            fs::create_dir(dir.join(folder))?;
        }
        create_file(&dir.join(path), data, false)?;
    }
    Ok(files.into_keys().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verify_the_embedded_starter_before_writing() -> Result<()> {
        let files = unpack(PAYLOAD)?;
        for path in [
            "vendor/app-sdk-0.1.2.tgz",
            "vendor/app-token-0.1.0.tgz",
            "dist/index.js",
            "public/index.html",
            "openapi.yml",
            "src/worker.ts",
            "pnpm-lock.yaml",
        ] {
            ensure!(
                files.get(path).is_some_and(|b| !b.is_empty()),
                "missing {path}"
            );
        }
        let mut altered = PAYLOAD.to_vec();
        altered[21] ^= 1;
        ensure!(unpack(&altered).is_err(), "accepted changed web starter");
        Ok(())
    }
}
