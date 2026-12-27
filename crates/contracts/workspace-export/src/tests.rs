//! The format's own controls: a round trip, determinism, the excludes, and every corruption the
//! verifier must catch (spec 019 A13-2) — each one a known-bad control a first-chunk check would pass.

use std::fs;
use std::io::Write as _;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;

use crate::{
    Check, FORMAT, MAX_LOG_BYTES, Manifest, Root, generate, pack, recipient_of, reencrypt, unpack,
    valid_recipient, verify,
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
const KEPT: [&str; 10] = [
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
    assert_eq!(restored.file_count, manifest.file_count);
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
    let figures = unpack(good.as_slice(), &keys.identity, None, &roots, true).unwrap();
    assert!(figures.file_count > 0);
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
