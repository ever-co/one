//! Release bundles as the registry serves them (agent-repo spec §8.3): a deterministic `tar.zst`
//! (entries sorted, mtime 0, uid/gid 0, modes normalised), its sha256, and — the v0 signature
//! contract the fake controller and the runtime share — an Ed25519 signature over the ASCII
//! lowercase hex digest.

use std::collections::BTreeSet;
use std::io::Read as _;

use anyhow::Context as _;
use sha2::Digest as _;

/// Lowercase hex sha256.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

fn safe(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn header(path: &str, size: u64, dir: bool) -> anyhow::Result<tar::Header> {
    let mut header = tar::Header::new_ustar();
    header
        .set_path(path)
        .with_context(|| format!("tar path {path}"))?;
    header.set_size(size);
    header.set_mode(if dir { 0o755 } else { 0o644 });
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_entry_type(if dir {
        tar::EntryType::Directory
    } else {
        tar::EntryType::Regular
    });
    header.set_cksum();
    Ok(header)
}

/// Packs `(path, contents)` files into a deterministic `tar.zst` (parent directories added).
///
/// # Errors
/// An absolute or `..` path; a duplicate; tar encoding.
pub fn pack_bundle(files: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
    let mut sorted: Vec<(&str, &[u8])> = files.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut dirs = BTreeSet::new();
    for (i, (path, _)) in sorted.iter().enumerate() {
        anyhow::ensure!(
            safe(path),
            "bundle path `{path}` must be relative, without `..`"
        );
        anyhow::ensure!(
            i == 0 || sorted[i - 1].0 != *path,
            "bundle path `{path}` appears twice"
        );
        let mut prefix = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            prefix.push_str(part);
            prefix.push('/');
            dirs.insert(prefix.clone());
        }
    }
    let mut builder = tar::Builder::new(Vec::new());
    for dir in &dirs {
        builder.append(&header(dir, 0, true)?, std::io::empty())?;
    }
    for (path, contents) in sorted {
        builder.append(&header(path, contents.len() as u64, false)?, contents)?;
    }
    let tar = builder.into_inner().context("finish the tar")?;
    Ok(ruzstd::encoding::compress_to_vec(
        tar.as_slice(),
        ruzstd::encoding::CompressionLevel::Fastest,
    ))
}

/// Unpacks a `tar.zst` into `(path, contents)` regular files, in archive order (tests).
///
/// # Errors
/// Not zstd or not tar.
pub fn unpack_bundle(bytes: &[u8]) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let decoder = ruzstd::decoding::StreamingDecoder::new(bytes)
        .map_err(|e| anyhow::anyhow!("not zstd: {e}"))?;
    let mut archive = tar::Archive::new(decoder);
    let mut out = Vec::new();
    for entry in archive.entries().context("not a tar")? {
        let mut entry = entry.context("a tar entry")?;
        if entry.header().entry_type() != tar::EntryType::Regular {
            continue;
        }
        let path = entry
            .path()
            .context("an entry path")?
            .to_string_lossy()
            .into_owned();
        let mut contents = Vec::new();
        entry.read_to_end(&mut contents)?;
        out.push((path, contents));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::{pack_bundle, sha256_hex, unpack_bundle};

    #[test]
    fn bundles_are_deterministic_and_round_trip() {
        let files: [(&str, &[u8]); 3] = [
            ("tools/mcp.toml", b"schema_version = 1\n"),
            ("agent.toml", b"schema_version = 1\n"),
            ("AGENT.md", b"# Agent\n"),
        ];
        let a = pack_bundle(&files).unwrap();
        let mut reversed = files;
        reversed.reverse();
        let b = pack_bundle(&reversed).unwrap();
        assert_eq!(
            sha256_hex(&a),
            sha256_hex(&b),
            "order does not change the bytes"
        );
        let back = unpack_bundle(&a).unwrap();
        let names: Vec<&str> = back.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["AGENT.md", "agent.toml", "tools/mcp.toml"]);
        assert_eq!(back[2].1, b"schema_version = 1\n");
        assert!(pack_bundle(&[("../etc/passwd", b"x")]).is_err());
        assert!(pack_bundle(&[("/abs", b"x")]).is_err());
        assert!(pack_bundle(&[("a", b"x"), ("a", b"y")]).is_err());
    }
}
