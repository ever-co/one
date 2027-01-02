//! The format's own controls: a round trip, determinism, the excludes, and every corruption the
//! verifier must catch (spec 019 A13-2) — each one a known-bad control a first-chunk check would pass.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::read::{Target, commit, link_stays};
use crate::{
    Check, FORMAT, MAX_ENTRIES, MAX_LOG_BYTES, Manifest, PackError, Refusal, Root, check_targets,
    discard_staging, generate, pack, recipient_of, reencrypt, unpack, valid_recipient, verify,
};

/// A deterministic, incompressible byte stream (xorshift), so the ciphertext spans many chunks.
fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        out.extend_from_slice(&seed.to_le_bytes());
    }
    out.truncate(len);
    out
}

struct Tree {
    dir: PathBuf,
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Tree {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ws-export-{}", ulid::Ulid::new()));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let path = self.dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

/// A machine-shaped `/srv`: two repositories, a task worktree, memory, the agent's home, plus every
/// kind of thing the export leaves out.
fn workspace() -> Tree {
    let t = Tree::new();
    t.write("workspace/acme/api/src/main.rs", b"fn main() {}\n");
    t.write("workspace/acme/api/README.md", b"# api\n");
    t.write("workspace/acme/api/.git/HEAD", b"ref: refs/heads/main\n");
    t.write(
        "workspace/acme/api/.git/refs/heads/main",
        b"0123456789abcdef0123456789abcdef01234567\n",
    );
    t.write("workspace/acme/api/node_modules/left-pad/index.js", b"x");
    t.write("workspace/acme/api/target/debug/app", b"binary");
    t.write("workspace/acme/web/dist/bundle.js", b"bundle");
    t.write("workspace/acme/web/.next/cache", b"cache");
    t.write("workspace/acme/web/blob.bin", &noise(300 * 1024, 7));
    t.write("work/task-1/notes.txt", b"working notes\n");
    t.write("memory/client/brief.md", b"the brief\n");
    t.write("home-agent/.claude/settings.json", b"{}\n");
    t.write("home-agent/.cache/huge", b"cached");
    t.write("home-agent/.npm/_cacache/x", b"npm");
    t.write("home-agent/.cargo/registry/index/y", b"registry");
    t.write("home-agent/.cargo/config.toml", b"[net]\n");
    t.write("home-agent/.local/share/docker/overlay2/l/x", b"layer");
    t.write("home-agent/.local/share/fish/history", b"kept");
    // `/srv/agent` is never a root: a sibling directory that must not appear.
    t.write("agent/releases/v1/agent.toml", b"ours");
    // A log over the limit (sparse where the filesystem allows) and a small one.
    let big = t.dir.join("work/task-1/run.log");
    let f = fs::File::create(&big).unwrap();
    f.set_len(MAX_LOG_BYTES + 1).unwrap();
    t.write("work/task-1/small.log", b"ok\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../README.md", t.dir.join("workspace/acme/api/src/readme"))
        .unwrap();
    t
}

/// The files the export keeps, relative to the root of the tree.
const KEPT: [&str; 11] = [
    "workspace/acme/api/src/main.rs",
    "workspace/acme/api/README.md",
    "workspace/acme/api/.git/HEAD",
    "workspace/acme/api/.git/refs/heads/main",
    "workspace/acme/web/blob.bin",
    "work/task-1/notes.txt",
    "work/task-1/small.log",
    "memory/client/brief.md",
    "home-agent/.claude/settings.json",
    "home-agent/.cargo/config.toml",
    "home-agent/.local/share/fish/history",
];

fn sealed(tree: &Tree, recipient: &str) -> (Manifest, Vec<u8>) {
    // The machine layout puts home-agent under state/; this tree keeps it at the top.
    let roots: Vec<Root> = ["workspace", "work", "memory", "home-agent"]
        .iter()
        .map(|n| Root::new(n, tree.dir.join(n)))
        .collect();
    pack(&roots, recipient, Vec::new()).unwrap()
}

#[test]
fn a_round_trip_keeps_the_workspace_and_leaves_out_the_rest() {
    let keys = generate();
    assert!(valid_recipient(&keys.recipient));
    assert_eq!(recipient_of(&keys.identity).unwrap(), keys.recipient);
    let tree = workspace();
    let (manifest, ciphertext) = sealed(&tree, &keys.recipient);
    assert_eq!(manifest.format, FORMAT);
    assert_eq!(manifest.file_count, KEPT.len() as u64, "{manifest:?}");
    let bytes: u64 = KEPT
        .iter()
        .map(|k| fs::metadata(tree.dir.join(k)).unwrap().len())
        .sum();
    assert_eq!(manifest.bytes, bytes);
    assert_eq!(
        manifest
            .git_heads
            .get("workspace/acme/api")
            .map(String::as_str),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    let figures = verify(ciphertext.as_slice(), &keys.identity, &manifest).unwrap();
    assert_eq!(figures.file_count, manifest.file_count);
    assert_eq!(figures.bytes, manifest.bytes);
    assert_eq!(figures.sha256_tar, manifest.sha256_tar);
    assert_eq!(figures.sha256_ciphertext, manifest.sha256_ciphertext);
    assert_eq!(figures.ciphertext_bytes, ciphertext.len() as u64);

    // Restore into a fresh instance: the tree comes back, the excludes do not.
    let fresh = Tree::new();
    let roots: Vec<Root> = ["workspace", "work", "memory", "home-agent"]
        .iter()
        .map(|n| Root::new(n, fresh.dir.join(n)))
        .collect();
    let restored = unpack(
        ciphertext.as_slice(),
        &keys.identity,
        Some(&manifest),
        &roots,
        false,
    )
    .unwrap();
    assert_eq!(restored.figures, figures);
    assert_eq!(restored.links_left_out, 0);
    for kept in KEPT {
        assert_eq!(
            fs::read(fresh.dir.join(kept)).unwrap(),
            fs::read(tree.dir.join(kept)).unwrap(),
            "{kept}"
        );
    }
    for gone in [
        "workspace/acme/api/node_modules",
        "workspace/acme/api/target",
        "workspace/acme/web/dist",
        "workspace/acme/web/.next",
        "home-agent/.cache",
        "home-agent/.npm",
        "home-agent/.cargo/registry",
        "home-agent/.local/share/docker",
        "work/task-1/run.log",
        "agent",
    ] {
        assert!(!fresh.dir.join(gone).exists(), "{gone} was exported");
    }
    assert!(fresh.dir.join("home-agent/.cargo/config.toml").exists());
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(fresh.dir.join("workspace/acme/api/src/readme")).unwrap(),
        Path::new("../README.md")
    );
    // A second restore into the same roots is refused: they hold files now.
    let again = unpack(
        ciphertext.as_slice(),
        &keys.identity,
        Some(&manifest),
        &roots,
        false,
    );
    assert_eq!(again.unwrap_err().check, Check::TargetNotEmpty);
    for root in &roots {
        let leftovers: Vec<_> = fs::read_dir(&root.path)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains("restore-"))
            .collect();
        assert!(leftovers.is_empty(), "staging directories left behind");
    }
}

#[test]
fn the_same_tree_gives_the_same_tar() {
    let keys = generate();
    let tree = workspace();
    let (a, ca) = sealed(&tree, &keys.recipient);
    let (b, cb) = sealed(&tree, &keys.recipient);
    assert_eq!(a.sha256_tar, b.sha256_tar);
    assert_ne!(ca, cb, "a fresh file key per export");
}

fn expect(check: Check, bytes: &[u8], identity: &str, manifest: &Manifest) {
    let error = verify(bytes, identity, manifest).unwrap_err();
    assert_eq!(error.check, check, "{error}");
}

/// A13-2: a byte flipped in the first, a middle and the last chunk, a truncation, trailing
/// garbage, a wrong key — each fails, and none is caught by looking at the first chunk only.
#[test]
fn every_corruption_fails_verification() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    assert!(good.len() > 4 * 64 * 1024, "several chunks: {}", good.len());
    let header = good.windows(4).position(|w| w == b"\n---").unwrap() + 60;
    for at in [header + 10, good.len() / 2, good.len() - 20] {
        let mut bad = good.clone();
        bad[at] ^= 0x01;
        expect(Check::Decrypt, &bad, &keys.identity, &manifest);
    }
    expect(
        Check::Decrypt,
        &good[..good.len() - 100],
        &keys.identity,
        &manifest,
    );
    expect(
        Check::Decrypt,
        &good[..good.len() / 2],
        &keys.identity,
        &manifest,
    );
    let mut longer = good.clone();
    longer.extend_from_slice(b"appended");
    expect(Check::Decrypt, &longer, &keys.identity, &manifest);
    expect(Check::Decrypt, &good, &generate().identity, &manifest);
    expect(Check::Identity, &good, "not a key", &manifest);
}

/// A13-2: a manifest that does not match what the object holds.
#[test]
fn a_manifest_that_lies_fails_verification() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    let mut m = manifest.clone();
    m.file_count -= 1;
    expect(Check::FileCount, &good, &keys.identity, &m);
    let mut m = manifest.clone();
    m.bytes += 1;
    expect(Check::Bytes, &good, &keys.identity, &m);
    let mut m = manifest.clone();
    m.sha256_tar = "00".repeat(32);
    expect(Check::Sha256Tar, &good, &keys.identity, &m);
    let mut m = manifest.clone();
    m.sha256_ciphertext = "00".repeat(32);
    expect(Check::Sha256Ciphertext, &good, &keys.identity, &m);
    // An empty ciphertext hash means "not computed": Ever One's own figure stands.
    let mut m = manifest;
    m.sha256_ciphertext = String::new();
    assert!(verify(good.as_slice(), &keys.identity, &m).is_ok());
}

/// Seals hand-made tar bytes (zstd + age), for archives the packer would never write.
fn seal(tar: &[u8], recipient: &str, after_frame: &[u8]) -> Vec<u8> {
    let mut plain =
        ruzstd::encoding::compress_to_vec(tar, ruzstd::encoding::CompressionLevel::Fastest);
    plain.extend_from_slice(after_frame);
    let recipient = crate::parse_recipient(recipient).unwrap();
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .unwrap();
    let mut out = Vec::new();
    let mut w = encryptor.wrap_output(&mut out).unwrap();
    w.write_all(&plain).unwrap();
    w.finish().unwrap();
    out
}

fn tar_with(name: &[u8], body: &[u8], end_marker: bool, trailing: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_old();
    header.as_old_mut().name[..name.len()].copy_from_slice(name);
    header.set_size(body.len() as u64);
    header.set_mode(0o644);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    let mut out = header.as_bytes().to_vec();
    out.extend_from_slice(body);
    out.resize(out.len().div_ceil(512) * 512, 0);
    if end_marker {
        out.extend_from_slice(&[0u8; 1024]);
    }
    out.extend_from_slice(trailing);
    out
}

#[test]
fn hostile_archives_are_refused() {
    let keys = generate();
    let m = |tar: &[u8]| Manifest {
        file_count: 1,
        bytes: 2,
        sha256_tar: {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(tar))
        },
        sha256_ciphertext: String::new(),
        git_heads: std::collections::BTreeMap::new(),
        skipped: 0,
        format: FORMAT.into(),
    };
    let ok = tar_with(b"workspace/a.txt", b"hi", true, b"");
    assert!(
        verify(
            seal(&ok, &keys.recipient, b"").as_slice(),
            &keys.identity,
            &m(&ok)
        )
        .is_ok()
    );
    for name in [
        &b"../escape.txt"[..],
        b"/etc/passwd",
        b"elsewhere/a.txt",
        b"workspace/../../x",
    ] {
        let tar = tar_with(name, b"hi", true, b"");
        expect(
            Check::Path,
            &seal(&tar, &keys.recipient, b""),
            &keys.identity,
            &m(&tar),
        );
    }
    let unterminated = tar_with(b"workspace/a.txt", b"hi", false, b"");
    expect(
        Check::Tar,
        &seal(&unterminated, &keys.recipient, b""),
        &keys.identity,
        &m(&unterminated),
    );
    let garbage = tar_with(b"workspace/a.txt", b"hi", true, b"junk");
    expect(
        Check::TrailingData,
        &seal(&garbage, &keys.recipient, b""),
        &keys.identity,
        &m(&garbage),
    );
    expect(
        Check::TrailingData,
        &seal(&ok, &keys.recipient, b"another frame"),
        &keys.identity,
        &m(&ok),
    );
    let mut bad_sum = ok.clone();
    bad_sum[0] ^= 0x01;
    expect(
        Check::Tar,
        &seal(&bad_sum, &keys.recipient, b""),
        &keys.identity,
        &m(&bad_sum),
    );
    expect(
        Check::Decompress,
        &seal_raw(b"not zstd at all", &keys.recipient),
        &keys.identity,
        &m(&ok),
    );
}

fn seal_raw(plain: &[u8], recipient: &str) -> Vec<u8> {
    let recipient = crate::parse_recipient(recipient).unwrap();
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .unwrap();
    let mut out = Vec::new();
    let mut w = encryptor.wrap_output(&mut out).unwrap();
    w.write_all(plain).unwrap();
    w.finish().unwrap();
    out
}

/// The hand-over: the copy opens with the customer's key and not with the instance's, and holds the
/// same tar.
#[test]
fn reencryption_moves_the_export_to_another_key() {
    let instance = generate();
    let customer = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &instance.recipient);
    let (copy, sha, len) = reencrypt(
        good.as_slice(),
        &instance.identity,
        &customer.recipient,
        Vec::new(),
    )
    .unwrap();
    assert_eq!(len, copy.len() as u64);
    assert_eq!(sha, {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(&copy))
    });
    let mut m = manifest.clone();
    m.sha256_ciphertext = String::new();
    let figures = verify(copy.as_slice(), &customer.identity, &m).unwrap();
    assert_eq!(figures.sha256_tar, manifest.sha256_tar);
    expect(Check::Decrypt, &copy, &instance.identity, &m);
    // A corrupted source is refused, not passed on.
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0x80;
    let err = reencrypt(
        bad.as_slice(),
        &instance.identity,
        &customer.recipient,
        Vec::new(),
    );
    assert_eq!(err.unwrap_err().check, Check::Decrypt);
    assert_eq!(
        reencrypt(good.as_slice(), &instance.identity, "age1nope", Vec::new())
            .unwrap_err()
            .check,
        Check::Output
    );
}

/// A bad export never touches the restore targets: no partial tree, no staging left behind.
#[test]
fn a_failed_restore_leaves_the_targets_alone() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    let mut bad = good;
    let mid = bad.len() / 2;
    bad[mid] ^= 0x01;
    let fresh = Tree::new();
    let roots: Vec<Root> = ["workspace", "work"]
        .iter()
        .map(|n| Root::new(n, fresh.dir.join(n)))
        .collect();
    let err = unpack(
        bad.as_slice(),
        &keys.identity,
        Some(&manifest),
        &roots,
        false,
    )
    .unwrap_err();
    assert_eq!(err.check, Check::Decrypt);
    assert_eq!(
        fs::read_dir(&fresh.dir).unwrap().count(),
        0,
        "targets this restore created are removed"
    );
    // A target that existed (empty, as a mount point would be) stays, empty.
    fs::create_dir_all(fresh.dir.join("workspace")).unwrap();
    let err = unpack(
        bad.as_slice(),
        &keys.identity,
        Some(&manifest),
        &roots,
        false,
    )
    .unwrap_err();
    assert_eq!(err.check, Check::Decrypt);
    assert_eq!(
        fs::read_dir(fresh.dir.join("workspace")).unwrap().count(),
        0
    );
}

#[test]
fn overwrite_moves_the_old_tree_aside() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    let fresh = Tree::new();
    fresh.write("workspace/old.txt", b"old");
    let roots = vec![Root::new("workspace", fresh.dir.join("workspace"))];
    // Only the workspace root is restored here, so the counts are not compared.
    drop(manifest);
    let restored = unpack(good.as_slice(), &keys.identity, None, &roots, true).unwrap();
    assert!(restored.figures.file_count > 0);
    assert!(fresh.dir.join("workspace/acme/api/README.md").exists());
    let aside: Vec<_> = fs::read_dir(fresh.dir.join("workspace"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".before-restore-")
        })
        .collect();
    assert_eq!(aside.len(), 1);
    assert!(aside[0].path().join("old.txt").exists());
    assert!(!fresh.dir.join("workspace/old.txt").exists());
}

#[test]
fn unknown_roots_are_refused() {
    let keys = generate();
    let t = Tree::new();
    let err = pack(
        &[Root::new("agent", t.dir.join("agent"))],
        &keys.recipient,
        Vec::new(),
    );
    assert!(matches!(err, Err(crate::PackError::Root(_))));
    let err = pack(
        &[Root::new("workspace", t.dir.join("w"))],
        "age1nope",
        Vec::new(),
    );
    assert!(matches!(err, Err(crate::PackError::Recipient(_))));
    // A missing root is left out; an export without the workspace root is refused (a machine whose
    // /srv did not mount must not produce a verified, empty export that opens the gate).
    let (m, c) = pack(
        &[Root::new("workspace", t.dir.join("w"))],
        &keys.recipient,
        Vec::new(),
    )
    .unwrap();
    assert_eq!(m.file_count, 0);
    assert_eq!(
        verify(c.as_slice(), &keys.identity, &m).unwrap_err().check,
        Check::MissingRoot
    );
    // An empty but present workspace is a valid (empty) export.
    fs::create_dir_all(t.dir.join("w")).unwrap();
    let (m, c) = pack(
        &[Root::new("workspace", t.dir.join("w"))],
        &keys.recipient,
        Vec::new(),
    )
    .unwrap();
    assert!(verify(c.as_slice(), &keys.identity, &m).is_ok());
}

/// Entry types the packer never writes are refused before their body is read, long names are
/// capped, and an export cannot expand without bound.
#[test]
fn hostile_entry_types_and_expansion_are_refused() {
    let keys = generate();
    let m = |tar: &[u8]| Manifest {
        file_count: 0,
        bytes: 0,
        sha256_tar: {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(tar))
        },
        sha256_ciphertext: String::new(),
        git_heads: std::collections::BTreeMap::new(),
        skipped: 0,
        format: FORMAT.into(),
    };
    for kind in [
        tar::EntryType::XHeader,
        tar::EntryType::GNUSparse,
        tar::EntryType::Link,
        tar::EntryType::Char,
        tar::EntryType::Fifo,
    ] {
        let mut tar = block(kind, b"workspace/x", &[0u8; 8]);
        tar.extend_from_slice(&[0u8; 1024]);
        expect(
            Check::Tar,
            &seal(&tar, &keys.recipient, b""),
            &keys.identity,
            &m(&tar),
        );
    }
    // A GNU long name larger than the cap.
    let mut tar = block(
        tar::EntryType::GNULongName,
        b"././@LongLink",
        &vec![b'a'; 100 * 1024],
    );
    tar.extend_from_slice(&[0u8; 1024]);
    expect(
        Check::Tar,
        &seal(&tar, &keys.recipient, b""),
        &keys.identity,
        &m(&tar),
    );
    // A long name of a sane size names the next entry.
    let long = format!("workspace/{}/f.txt", "d".repeat(300));
    let mut body = long.clone().into_bytes();
    body.push(0);
    let mut tar = block(tar::EntryType::GNULongName, b"././@LongLink", &body);
    tar.extend(block(tar::EntryType::Regular, b"workspace/short", b"hi"));
    tar.extend_from_slice(&[0u8; 1024]);
    let mut manifest = m(&tar);
    manifest.file_count = 1;
    manifest.bytes = 2;
    let figures = verify(
        seal(&tar, &keys.recipient, b"").as_slice(),
        &keys.identity,
        &manifest,
    )
    .unwrap();
    assert_eq!(figures.file_count, 1);
}

/// One header of `kind` named `name` and its body, padded to blocks (no terminator).
fn block(kind: tar::EntryType, name: &[u8], body: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
    header.set_size(body.len() as u64);
    header.set_mode(0o644);
    header.set_entry_type(kind);
    header.set_cksum();
    let mut out = header.as_bytes().to_vec();
    out.extend_from_slice(body);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

/// A small export that decompresses to more than the expansion cap fails as `decompress`.
#[test]
fn an_export_cannot_expand_without_bound() {
    let keys = generate();
    // 40 MiB of zeros in one regular file (the cap is 4 MiB + 64x in this crate's tests): a few
    // KiB once compressed.
    let size: u64 = 40 * 1024 * 1024;
    let mut header = tar::Header::new_gnu();
    header.set_path("workspace/zeros").unwrap();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_cksum();
    let source = std::io::Read::chain(
        header.as_bytes().as_slice(),
        std::io::Read::take(std::io::repeat(0), size + 1024),
    );
    let compressed =
        ruzstd::encoding::compress_to_vec(source, ruzstd::encoding::CompressionLevel::Fastest);
    assert!(compressed.len() < 64 * 1024, "{}", compressed.len());
    let sealed = seal_raw(&compressed, &keys.recipient);
    let m = Manifest {
        file_count: 1,
        bytes: size,
        sha256_tar: "0".repeat(64),
        sha256_ciphertext: String::new(),
        git_heads: std::collections::BTreeMap::new(),
        skipped: 0,
        format: FORMAT.into(),
    };
    expect(Check::Decompress, &sealed, &keys.identity, &m);
}

/// The entries of a directory, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A manifest of a hand-made tar.
fn manifest_of(tar: &[u8], file_count: u64, bytes: u64) -> Manifest {
    use sha2::Digest as _;
    Manifest {
        file_count,
        bytes,
        sha256_tar: hex::encode(sha2::Sha256::digest(tar)),
        sha256_ciphertext: String::new(),
        git_heads: std::collections::BTreeMap::new(),
        skipped: 0,
        format: FORMAT.into(),
    }
}

fn symlink_block(name: &[u8], target: &str) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_link_name_literal(target).unwrap();
    header.set_cksum();
    header.as_bytes().to_vec()
}

/// A restore of hostile archives: nothing is written outside the roots, nothing stays inside them.
#[test]
fn a_restore_refuses_hostile_archives_and_writes_nothing() {
    let keys = generate();
    let mut hostile: Vec<(Vec<u8>, Check)> = [
        &b"../escape.txt"[..],
        b"/escape.txt",
        b"elsewhere/a.txt",
        b"workspace/../../escape.txt",
    ]
    .iter()
    .map(|name| (tar_with(name, b"hi", true, b""), Check::Path))
    .collect();
    for kind in [
        tar::EntryType::Link,
        tar::EntryType::Char,
        tar::EntryType::Block,
        tar::EntryType::Fifo,
        tar::EntryType::GNUSparse,
    ] {
        // A good file first: it must not survive either.
        let mut tar = block(tar::EntryType::Regular, b"workspace/good.txt", b"good");
        tar.extend(block(kind, b"workspace/x", b""));
        tar.extend_from_slice(&[0u8; 1024]);
        hostile.push((tar, Check::Tar));
    }
    for (tar, check) in hostile {
        let fresh = Tree::new();
        let root = fresh.dir.join("srv/workspace");
        fs::create_dir_all(&root).unwrap();
        let error = unpack(
            seal(&tar, &keys.recipient, b"").as_slice(),
            &keys.identity,
            None,
            &[Root::new("workspace", &root)],
            false,
        )
        .unwrap_err();
        assert_eq!(error.check, check, "{error}");
        assert_eq!(listing(&root), Vec::<String>::new());
        assert_eq!(listing(&fresh.dir), ["srv"]);
        assert_eq!(listing(&fresh.dir.join("srv")), ["workspace"]);
    }
}

/// The rule that decides whether a link is created, on its text alone.
#[test]
fn a_link_may_not_leave_the_restored_roots() {
    let base = std::env::temp_dir().join("srv");
    let (workspace, home) = (base.join("workspace"), base.join("home-agent"));
    let bases = [workspace.as_path(), home.as_path()];
    let stays = |rel: &str, target: &Path| link_stays(Path::new(rel), target, &bases);
    for (rel, target) in [
        ("a/b/link", "../../README.md"),
        ("a/b/link", "./x/y"),
        ("link", "a/b"),
        ("a/link", ".."),
    ] {
        assert!(stays(rel, Path::new(target)), "{rel} -> {target}");
    }
    assert!(stays("link", &workspace.join("acme/api")));
    assert!(
        stays("link", &home.join(".config/x")),
        "another restored root"
    );
    for (rel, target) in [
        ("link", ".."),
        ("link", "../other"),
        ("a/b/link", "../../../etc/passwd"),
        // Climbs out through a directory that may itself be a link.
        ("a/link", "b/../../../etc"),
        ("a/b/link", "x/../y"),
        ("link", "/etc/passwd"),
        ("link", "/"),
        ("link", ""),
    ] {
        assert!(!stays(rel, Path::new(target)), "{rel} -> {target}");
    }
    assert!(!stays("link", &workspace.join("../agent/releases")));
    assert!(!stays("link", &base.join("workspace-2/x")), "a prefix only");
    assert!(!stays("link", &base));
}

/// Links that leave the roots are not created and are counted; the files come back all the same. A
/// link inside the root is never written through.
#[test]
fn links_that_leave_are_left_out_and_counted() {
    let keys = generate();
    let mut tar = block(tar::EntryType::Regular, b"workspace/kept.txt", b"hi");
    tar.extend(symlink_block(b"workspace/inside", "kept.txt"));
    tar.extend(symlink_block(b"workspace/passwd", "/etc/passwd"));
    tar.extend(symlink_block(b"workspace/up", "../../.."));
    tar.extend_from_slice(&[0u8; 1024]);
    let fresh = Tree::new();
    let root = fresh.dir.join("workspace");
    let roots = [Root::new("workspace", &root)];
    let restored = unpack(
        seal(&tar, &keys.recipient, b"").as_slice(),
        &keys.identity,
        Some(&manifest_of(&tar, 1, 2)),
        &roots,
        false,
    )
    .unwrap();
    assert_eq!(fs::read(root.join("kept.txt")).unwrap(), b"hi");
    for gone in ["passwd", "up"] {
        assert!(fs::symlink_metadata(root.join(gone)).is_err(), "{gone}");
    }
    #[cfg(unix)]
    {
        assert_eq!(restored.links_left_out, 2);
        assert_eq!(fs::read(root.join("inside")).unwrap(), b"hi");
        let mut tar = block(tar::EntryType::Directory, b"workspace/real", b"");
        tar.extend(symlink_block(b"workspace/alias", "real"));
        tar.extend(block(tar::EntryType::Regular, b"workspace/alias/x", b"hi"));
        tar.extend_from_slice(&[0u8; 1024]);
        let error = unpack(
            seal(&tar, &keys.recipient, b"").as_slice(),
            &keys.identity,
            None,
            &roots,
            true,
        )
        .unwrap_err();
        assert_eq!(error.check, Check::Path);
        assert!(root.join("kept.txt").exists(), "the targets are untouched");
    }
    #[cfg(not(unix))]
    assert_eq!(restored.links_left_out, 3, "this platform has no links");
}

/// Count and size bombs stop at the manifest's figures, before the entry that exceeds them is
/// written: these archives end inside that entry, so reading it would fail with another check.
#[test]
fn a_restore_stops_at_the_manifests_figures() {
    let keys = generate();
    let oversized = |size: u64| {
        let mut header = tar::Header::new_gnu();
        header.set_path("workspace/second").unwrap();
        header.set_size(size);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        let mut tar = block(tar::EntryType::Regular, b"workspace/first", b"hi");
        tar.extend_from_slice(header.as_bytes());
        tar
    };
    for (size, files, bytes, check) in [
        (3, 1, 100, Check::FileCount),
        (1 << 40, 2, 100, Check::Bytes),
        (u64::MAX >> 1, 2, 100, Check::Bytes),
    ] {
        let tar = oversized(size);
        let fresh = Tree::new();
        let error = unpack(
            seal(&tar, &keys.recipient, b"").as_slice(),
            &keys.identity,
            Some(&manifest_of(&tar, files, bytes)),
            &[Root::new("workspace", fresh.dir.join("workspace"))],
            false,
        )
        .unwrap_err();
        assert_eq!(error.check, check, "{error}");
        assert_eq!(listing(&fresh.dir), Vec::<String>::new());
    }
}

/// Entries the manifest does not count (directories, links) are limited too, on both sides.
#[test]
fn an_export_has_a_limited_number_of_entries() {
    let keys = generate();
    let mut tar = Vec::new();
    for i in 0..=MAX_ENTRIES {
        let name = format!("workspace/d{i}");
        tar.extend(block(tar::EntryType::Directory, name.as_bytes(), b""));
    }
    tar.extend_from_slice(&[0u8; 1024]);
    let fresh = Tree::new();
    let roots = [Root::new("workspace", fresh.dir.join("workspace"))];
    let error = unpack(
        seal(&tar, &keys.recipient, b"").as_slice(),
        &keys.identity,
        Some(&manifest_of(&tar, 0, 0)),
        &roots,
        false,
    )
    .unwrap_err();
    assert_eq!(error.check, Check::Tar);
    assert!(error.detail.contains("entries"), "{error}");
    assert_eq!(listing(&fresh.dir), Vec::<String>::new());

    for i in 0..MAX_ENTRIES {
        fs::create_dir_all(fresh.dir.join(format!("workspace/d{i}"))).unwrap();
    }
    // The root itself is an entry: one too many.
    let error = pack(&roots, &keys.recipient, Vec::new()).unwrap_err();
    let PackError::Source(error) = error else {
        panic!("{error}");
    };
    assert_eq!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<Refusal>())
            .cloned(),
        Some(Refusal::TooManyEntries(MAX_ENTRIES))
    );
    fs::remove_dir(fresh.dir.join("workspace/d0")).unwrap();
    let (manifest, sealed) = pack(&roots, &keys.recipient, Vec::new()).unwrap();
    let again = Tree::new();
    unpack(
        sealed.as_slice(),
        &keys.identity,
        Some(&manifest),
        &[Root::new("workspace", again.dir.join("workspace"))],
        false,
    )
    .expect("what the packer writes at its limit restores");
}

/// What a killed restore left is removed by the next one (or by [`discard_staging`]), is never taken
/// for the customer's files, and is never exported; a directory that merely looks alike is theirs.
#[test]
fn a_killed_restore_leaves_nothing_behind_for_long() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    let fresh = Tree::new();
    fresh.write(
        "workspace/.restore-0123456789abcdef/acme/half.txt",
        b"plain",
    );
    fresh.write("work/.restore-fedcba9876543210/half.txt", b"plain");
    let roots: Vec<Root> = ["workspace", "work", "memory", "home-agent"]
        .iter()
        .map(|n| Root::new(n, fresh.dir.join(n)))
        .collect();
    let (empty, _) = pack(&roots, &keys.recipient, Vec::new()).unwrap();
    assert_eq!(empty.file_count, 0, "a leftover is not exported");
    unpack(
        good.as_slice(),
        &keys.identity,
        Some(&manifest),
        &roots,
        false,
    )
    .unwrap();
    assert_eq!(listing(&fresh.dir.join("workspace")), ["acme"]);
    assert_eq!(listing(&fresh.dir.join("work")), ["task-1"]);

    let theirs = Tree::new();
    theirs.write("workspace/.restore-notes/a.txt", b"mine");
    theirs.write("workspace/.restore-0123456789ABCDEF/a.txt", b"mine");
    theirs.write("workspace/.restore-00000000000000000/a.txt", b"mine");
    theirs.write("workspace/repo/.restore-0123456789abcdef/a.txt", b"mine");
    theirs.write("workspace/.before-restore-0123456789abcdef/a.txt", b"kept");
    let roots = [Root::new("workspace", theirs.dir.join("workspace"))];
    let before = listing(&theirs.dir.join("workspace"));
    assert_eq!(discard_staging(&roots).unwrap(), 0);
    assert_eq!(listing(&theirs.dir.join("workspace")), before);
    assert_eq!(
        check_targets(&roots, false).unwrap_err().check,
        Check::TargetNotEmpty
    );
    let (manifest, _) = pack(&roots, &keys.recipient, Vec::new()).unwrap();
    assert_eq!(manifest.file_count, 5);
    theirs.write("workspace/.restore-00112233445566aa/half.txt", b"plain");
    assert_eq!(discard_staging(&roots).unwrap(), 1);
    assert_eq!(listing(&theirs.dir.join("workspace")), before);
}

/// Runs `during` once, when half of the export has been read.
struct HalfWay<'a, F: FnMut()> {
    inner: &'a [u8],
    at: usize,
    during: F,
}

impl<F: FnMut()> std::io::Read for HalfWay<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.at > 0 && self.inner.len() <= self.at {
            self.at = 0;
            (self.during)();
        }
        std::io::Read::read(&mut self.inner, buf)
    }
}

/// The targets are checked again right before the moves: a file written while the export was read is
/// neither replaced nor mixed with the copy.
#[test]
fn files_written_during_a_restore_are_not_overwritten() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    // A name the copy has too, and one it has not.
    for name in ["acme", "notes.txt"] {
        let fresh = Tree::new();
        fs::create_dir_all(fresh.dir.join("workspace")).unwrap();
        let roots = [Root::new("workspace", fresh.dir.join("workspace"))];
        let late = fresh.dir.join("workspace").join(name);
        let error = unpack(
            HalfWay {
                inner: &good,
                at: good.len() / 2,
                during: || fs::write(&late, b"new work").unwrap(),
            },
            &keys.identity,
            Some(&manifest),
            &roots,
            false,
        )
        .unwrap_err();
        assert_eq!(error.check, Check::TargetNotEmpty);
        assert_eq!(fs::read(&late).unwrap(), b"new work");
        assert_eq!(listing(&fresh.dir.join("workspace")), [name]);
    }
}

/// A copy that reads well but is not the export the manifest describes (fewer files, fewer bytes,
/// another tar) is not restored.
#[test]
fn a_restore_compares_the_whole_copy_with_the_manifest() {
    let keys = generate();
    let tree = workspace();
    let (manifest, good) = sealed(&tree, &keys.recipient);
    let change = |edit: &dyn Fn(&mut Manifest)| {
        let mut m = manifest.clone();
        edit(&mut m);
        m
    };
    for (m, check) in [
        (change(&|m| m.file_count += 1), Check::FileCount),
        (change(&|m| m.bytes += 1), Check::Bytes),
        (change(&|m| m.sha256_tar = "0".repeat(64)), Check::Sha256Tar),
        (
            change(&|m| m.sha256_ciphertext = "0".repeat(64)),
            Check::Sha256Ciphertext,
        ),
    ] {
        let fresh = Tree::new();
        let roots = [Root::new("workspace", fresh.dir.join("workspace"))];
        let error = unpack(good.as_slice(), &keys.identity, Some(&m), &roots, false).unwrap_err();
        assert_eq!(error.check, check, "{error}");
        assert_eq!(listing(&fresh.dir), Vec::<String>::new());
    }
}

/// The moves into place are all or nothing: when one fails, the targets hold what they held.
#[test]
fn a_move_that_fails_undoes_the_ones_before_it() {
    let fresh = Tree::new();
    fresh.write("workspace/old/a.txt", b"old a");
    fresh.write("workspace/b.txt", b"old b");
    fresh.write("workspace/.restore-0123456789abcdef/old/a.txt", b"new a");
    fresh.write("workspace/.restore-0123456789abcdef/c.txt", b"new c");
    fresh.write("work/w.txt", b"old w");
    let target = |name: &str| Target {
        name: name.to_owned(),
        path: fresh.dir.join(name),
        created: false,
        stage: fresh.dir.join(name).join(".restore-0123456789abcdef"),
    };
    // The second root's staging directory is missing: its moves cannot even be listed.
    let error = commit(
        &[target("workspace"), target("work")],
        "0123456789abcdef",
        true,
    )
    .unwrap_err();
    assert_eq!(error.check, Check::Output);
    assert_eq!(
        listing(&fresh.dir.join("workspace")),
        [".restore-0123456789abcdef", "b.txt", "old"]
    );
    assert_eq!(listing(&fresh.dir.join("work")), ["w.txt"]);
    let read = |rel: &str| fs::read(fresh.dir.join(rel)).unwrap();
    assert_eq!(read("workspace/old/a.txt"), b"old a");
    assert_eq!(read("workspace/b.txt"), b"old b");
    assert_eq!(read("work/w.txt"), b"old w");
    // With both there, everything moves and the old entries are kept.
    fresh.write("work/.restore-0123456789abcdef/w2.txt", b"new w");
    commit(
        &[target("workspace"), target("work")],
        "0123456789abcdef",
        true,
    )
    .unwrap();
    assert_eq!(read("workspace/old/a.txt"), b"new a");
    assert_eq!(
        read("workspace/.before-restore-0123456789abcdef/old/a.txt"),
        b"old a"
    );
    assert_eq!(
        read("work/.before-restore-0123456789abcdef/w.txt"),
        b"old w"
    );
}

/// Rootless Docker runs on its data while a restore replaces the home around it: the data stays where
/// it is, whether the export has a `.local` of its own or not.
#[test]
fn overwrite_keeps_dockers_data_in_its_place() {
    const DATA: &str = "home-agent/.local/share/docker/volumes/db/_data/rows";
    let keys = generate();
    for (has_local, tree) in [(true, workspace()), (false, Tree::new())] {
        if !has_local {
            tree.write("workspace/a.txt", b"a");
            tree.write("home-agent/.profile", b"theirs");
        }
        let (manifest, good) = sealed(&tree, &keys.recipient);
        let fresh = Tree::new();
        fresh.write(DATA, b"rows");
        fresh.write("home-agent/.local/bin/tool", b"old tool");
        fresh.write("home-agent/.profile", b"ours");
        let roots: Vec<Root> = ["workspace", "work", "home-agent"]
            .iter()
            .map(|n| Root::new(n, fresh.dir.join(n)))
            .collect();
        unpack(
            good.as_slice(),
            &keys.identity,
            Some(&manifest),
            &roots,
            true,
        )
        .unwrap();
        let home = fresh.dir.join("home-agent");
        assert_eq!(fs::read(fresh.dir.join(DATA)).unwrap(), b"rows");
        assert_eq!(
            home.join(".local/share/fish/history").exists(),
            has_local,
            "the export's own files are beside it"
        );
        let aside = fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".before-restore-")
            })
            .expect("the old entries")
            .path();
        assert_eq!(
            fs::read(aside.join(".local/bin/tool")).unwrap(),
            b"old tool"
        );
        assert!(!aside.join(".local/share/docker").exists());
        assert!(!home.join(".local/bin/tool").exists());
    }
}

/// Docker's data is never lost: a restore that fails leaves it in its place, and one whose export has
/// a file where its directory has to be leaves it with the old entries.
#[test]
fn dockers_data_survives_a_failed_restore_and_an_export_in_its_way() {
    const STAGE: &str = ".restore-0123456789abcdef";
    const ROWS: &str = ".local/share/docker/volumes/db/_data/rows";
    let target = |tree: &Tree, name: &str| Target {
        name: name.to_owned(),
        path: tree.dir.join(name),
        created: false,
        stage: tree.dir.join(name).join(STAGE),
    };
    let home = |staged: &str| {
        let fresh = Tree::new();
        fresh.write(&format!("home-agent/{ROWS}"), b"rows");
        fresh.write(&format!("home-agent/{STAGE}/{staged}"), b"new");
        fresh.write("work/w.txt", b"old w");
        fresh
    };
    // The next root's staging directory is missing, so every move is undone.
    let fresh = home(".local/share/fish/history");
    commit(
        &[target(&fresh, "home-agent"), target(&fresh, "work")],
        "0123456789abcdef",
        true,
    )
    .unwrap_err();
    assert_eq!(listing(&fresh.dir.join("home-agent")), [".local", STAGE]);
    let read = |tree: &Tree, rel: &str| fs::read(tree.dir.join("home-agent").join(rel)).unwrap();
    assert_eq!(read(&fresh, ROWS), b"rows");
    assert!(!fresh.dir.join("home-agent/.local/share/fish").exists());
    for in_the_way in [".local", ".local/share", ".local/share/docker"] {
        let fresh = home(in_the_way);
        commit(&[target(&fresh, "home-agent")], "0123456789abcdef", true).unwrap();
        assert_eq!(read(&fresh, in_the_way), b"new");
        assert_eq!(
            read(&fresh, &format!(".before-restore-0123456789abcdef/{ROWS}")),
            b"rows"
        );
    }
}

/// An error travels to the controller and into records: it never names a file of the workspace.
#[test]
fn an_error_names_no_file_of_the_workspace() {
    let keys = generate();
    // A size field that is not a number: the tar library's own message names the entry.
    let mut tar = tar_with(b"workspace/payroll-2026.xlsx", b"hi", true, b"");
    tar[124..136].copy_from_slice(b"zzzzzzzzzzz\0");
    let sum: u32 = tar[..512]
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                u32::from(*b)
            }
        })
        .sum();
    tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let fresh = Tree::new();
    fresh.write("workspace/contract.txt", b"x");
    let roots = [Root::new("workspace", fresh.dir.join("workspace"))];
    let sealed = seal(&tar, &keys.recipient, b"");
    let bad = unpack(sealed.as_slice(), &keys.identity, None, &roots, true).unwrap_err();
    assert_eq!(bad.check, Check::Tar, "{bad}");
    assert!(!bad.to_string().contains("payroll"), "{bad}");
    let full = unpack(sealed.as_slice(), &keys.identity, None, &roots, false).unwrap_err();
    assert_eq!(full.check, Check::TargetNotEmpty);
    assert!(
        !full.to_string().contains("contract")
            && !full.to_string().contains(fresh.dir.to_str().unwrap()),
        "{full}"
    );
}

/// Private things stay private, and no set-uid bit is restored.
#[cfg(unix)]
#[test]
fn modes_come_back_without_special_bits() {
    use std::os::unix::fs::PermissionsExt as _;
    let keys = generate();
    let entry = |kind, name: &[u8], body: &[u8], mode| {
        let mut b = block(kind, name, body);
        let mut header = tar::Header::new_gnu();
        header.as_mut_bytes().copy_from_slice(&b[..512]);
        header.set_mode(mode);
        header.set_cksum();
        b[..512].copy_from_slice(header.as_bytes());
        b
    };
    let mut tar = entry(tar::EntryType::Directory, b"workspace/.ssh", b"", 0o700);
    tar.extend(entry(
        tar::EntryType::Regular,
        b"workspace/.ssh/id",
        b"hi",
        0o600,
    ));
    tar.extend(entry(
        tar::EntryType::Regular,
        b"workspace/run",
        b"hi",
        0o4755,
    ));
    tar.extend(entry(
        tar::EntryType::Directory,
        b"workspace/ro",
        b"",
        0o555,
    ));
    tar.extend(entry(
        tar::EntryType::Regular,
        b"workspace/ro/x",
        b"hi",
        0o444,
    ));
    tar.extend_from_slice(&[0u8; 1024]);
    let fresh = Tree::new();
    let root = fresh.dir.join("workspace");
    unpack(
        seal(&tar, &keys.recipient, b"").as_slice(),
        &keys.identity,
        None,
        &[Root::new("workspace", &root)],
        false,
    )
    .unwrap();
    for (path, mode) in [
        (".ssh", 0o700),
        (".ssh/id", 0o600),
        ("run", 0o755),
        ("ro", 0o755),
        ("ro/x", 0o444),
    ] {
        let found = fs::metadata(root.join(path)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(found, mode, "{path}: {found:o}");
    }
}

/// A writer that fails part-way: the pack reports it instead of panicking in the encoder.
#[test]
fn a_failing_output_is_an_error_not_a_panic() {
    #[derive(Debug)]
    struct Fails(usize);
    impl std::io::Write for Fails {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0 < b.len() {
                return Err(std::io::Error::other("disk full"));
            }
            self.0 -= b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let keys = generate();
    let tree = workspace();
    let roots: Vec<Root> = ["workspace", "work"]
        .iter()
        .map(|n| Root::new(n, tree.dir.join(n)))
        .collect();
    let err = pack(&roots, &keys.recipient, Fails(100_000));
    assert!(matches!(err, Err(crate::PackError::Output(_))), "{err:?}");
}
