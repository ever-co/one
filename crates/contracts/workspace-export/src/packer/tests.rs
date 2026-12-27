use std::fs;
use std::io::{Cursor, Read as _};
use std::str::FromStr as _;

use crate::{Check, Packer, Root, generate, pack, parse_identity, verify, verify_in};

/// The roots of a backup archive (spec 036 / H15 decision 15), `meta` required.
const BACKUP: [&str; 3] = ["meta", "dump", "volume"];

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

/// The archive's entries in order: `(name, bytes)`, through age, zstd and tar.
fn entries(archive: &[u8], identity: &str) -> Vec<(String, Vec<u8>)> {
    let identity = age::x25519::Identity::from_str(identity).unwrap();
    let plain = age::Decryptor::new(archive)
        .unwrap()
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .unwrap();
    let tar = ruzstd::decoding::StreamingDecoder::new(plain).unwrap();
    let mut out = Vec::new();
    for entry in tar::Archive::new(tar).entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        out.push((name, bytes));
    }
    out
}

/// Two recipients each open the archive alone; a stream is cut into chunked entries that
/// concatenate back to it, and `verify_in` passes with the backup roots (`verify`, held to the
/// export roots, refuses them: the control).
#[test]
fn a_streamed_archive_opens_for_either_recipient_and_its_parts_concatenate() {
    let (a, b) = (generate(), generate());
    let dump = noise(3 * 1024 + 17, 7);
    let mut packer = Packer::new(&[&a.recipient, &b.recipient], Vec::new()).unwrap();
    packer
        .add_bytes("meta/backup.json", b"{\"engine\":\"postgres\"}")
        .unwrap();
    let parts = packer
        .add_stream("dump/main", Cursor::new(dump.clone()), 1024)
        .unwrap();
    assert_eq!(parts, 4);
    let (manifest, archive) = packer.finish().unwrap();
    assert_eq!(manifest.file_count, 5);
    assert_eq!(manifest.bytes, 21 + dump.len() as u64);
    for identity in [&a.identity, &b.identity] {
        let figures = verify_in(&archive[..], identity, &manifest, &BACKUP).unwrap();
        assert_eq!(figures.file_count, 5);
    }
    assert_eq!(
        verify(&archive[..], &a.identity, &manifest)
            .unwrap_err()
            .check,
        Check::Path
    );
    let all = entries(&archive, &b.identity);
    let names: Vec<&str> = all.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "meta/backup.json",
            "dump/main.part-00001",
            "dump/main.part-00002",
            "dump/main.part-00003",
            "dump/main.part-00004",
        ]
    );
    let joined: Vec<u8> = all
        .iter()
        .filter(|(n, _)| n.starts_with("dump/main.part-"))
        .flat_map(|(_, b)| b.clone())
        .collect();
    assert_eq!(joined, dump);
}

/// An empty stream is one empty part, so a restore still finds it; a stream of exactly one chunk
/// is one part.
#[test]
fn an_empty_stream_is_one_empty_part() {
    let key = generate();
    let mut packer = Packer::new(&[&key.recipient], Vec::new()).unwrap();
    packer.add_bytes("meta/backup.json", b"{}").unwrap();
    assert_eq!(
        packer
            .add_stream("dump/empty", Cursor::new(Vec::new()), 64)
            .unwrap(),
        1
    );
    assert_eq!(
        packer
            .add_stream("dump/one", Cursor::new(vec![1_u8; 64]), 64)
            .unwrap(),
        1
    );
    let (manifest, archive) = packer.finish().unwrap();
    verify_in(&archive[..], &key.identity, &manifest, &BACKUP).unwrap();
    let all = entries(&archive, &key.identity);
    assert_eq!(all[1], ("dump/empty.part-00001".to_owned(), Vec::new()));
    assert_eq!(all[2].1.len(), 64);
    // Without its `meta` the archive is refused (A-H15-3's control of a whole archive).
    let mut bare = Packer::new(&[&key.recipient], Vec::new()).unwrap();
    bare.add_stream("dump/x", Cursor::new(vec![1_u8; 8]), 64)
        .unwrap();
    let (manifest, archive) = bare.finish().unwrap();
    assert_eq!(
        verify_in(&archive[..], &key.identity, &manifest, &BACKUP)
            .unwrap_err()
            .check,
        Check::MissingRoot
    );
}

/// A directory added to a `Packer` counts as `pack` counts the same tree.
#[test]
fn a_directory_counts_as_pack_counts_it() {
    let dir = std::env::temp_dir().join(format!("packer-{}", ulid::Ulid::new()));
    fs::create_dir_all(dir.join("src/node_modules")).unwrap();
    fs::write(dir.join("src/a.txt"), noise(5000, 3)).unwrap();
    fs::write(dir.join("src/node_modules/skipped.js"), b"x").unwrap();
    fs::write(dir.join("b.bin"), noise(70_000, 9)).unwrap();
    let key = generate();
    let (expected, _) = pack(&[Root::new("workspace", &dir)], &key.recipient, Vec::new()).unwrap();
    let mut packer = Packer::new(&[&key.recipient], Vec::new()).unwrap();
    packer.add_dir("workspace", &dir).unwrap();
    let (manifest, archive) = packer.finish().unwrap();
    assert_eq!(
        (manifest.file_count, manifest.bytes),
        (expected.file_count, expected.bytes)
    );
    verify(&archive[..], &key.identity, &manifest).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

/// One flipped byte, or a truncation, fails verification; the intact archive passes (control).
#[test]
fn a_flipped_byte_or_a_truncation_fails_verification() {
    let key = generate();
    let mut packer = Packer::new(&[&key.recipient], Vec::new()).unwrap();
    packer.add_bytes("meta/backup.json", b"{}").unwrap();
    packer
        .add_stream("dump/main", Cursor::new(noise(200_000, 11)), 64 * 1024)
        .unwrap();
    let (manifest, archive) = packer.finish().unwrap();
    verify_in(&archive[..], &key.identity, &manifest, &BACKUP).unwrap();
    let mut flipped = archive.clone();
    let at = flipped.len() / 2;
    flipped[at] ^= 0x01;
    assert!(verify_in(&flipped[..], &key.identity, &manifest, &BACKUP).is_err());
    let cut = &archive[..archive.len() - 100];
    assert!(verify_in(cut, &key.identity, &manifest, &BACKUP).is_err());
}

/// Names leave no root and no parent; a chunk is never zero; no recipient, no archive.
#[test]
fn bad_names_chunks_and_recipients_are_refused() {
    let key = generate();
    assert!(Packer::new(&[], Vec::new()).is_err());
    assert!(Packer::new(&["not-a-recipient"], Vec::new()).is_err());
    let mut packer = Packer::new(&[&key.recipient], Vec::new()).unwrap();
    for name in ["", "../x", "/etc/passwd", "dump/../../x"] {
        assert!(packer.add_bytes(name, b"x").is_err(), "{name}");
    }
    assert!(
        packer
            .add_stream("dump/x", Cursor::new(vec![1]), 0)
            .is_err()
    );
    assert!(parse_identity(&key.identity).is_ok());
}
