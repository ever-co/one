use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::*;

/// A fresh directory that is removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(what: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("ever-one-archive-{what}-{}", ulid::Ulid::new()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const KEY: &str = "a-volume-key-of-512-random-bits-in-the-real-thing";

/// A volume's tree: nested directories, an empty file, a binary one, a long and a non-ASCII name.
fn tree(root: &Path) {
    fs::create_dir_all(root.join("db/pg_wal")).unwrap();
    fs::create_dir_all(root.join("empty")).unwrap();
    fs::write(
        root.join("db/base.dat"),
        b"the marker of the volume's own data",
    )
    .unwrap();
    fs::write(
        root.join("db/pg_wal/000001"),
        (0..=255u8).cycle().take(200_000).collect::<Vec<_>>(),
    )
    .unwrap();
    fs::write(root.join("zero"), b"").unwrap();
    fs::write(root.join("café.txt"), "non-ASCII").unwrap();
    let long = "n".repeat(140);
    fs::write(root.join(&long), "a GNU long name").unwrap();
}

/// Every file under `root` with its content, by `/` path.
fn files(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                let rel = entry.path().strip_prefix(root).unwrap().to_path_buf();
                out.push((slash(&rel), fs::read(entry.path()).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn packed(root: &Path, key: Option<&str>) -> (Manifest, Vec<u8>) {
    pack(root, key, Vec::new()).unwrap()
}

#[test]
fn an_archive_unpacks_to_the_tree_it_was_packed_from() {
    let (from, into) = (Scratch::new("from"), Scratch::new("into"));
    tree(&from.0);
    let (manifest, bytes) = packed(&from.0, None);
    assert_eq!(manifest.format, FORMAT);
    assert_eq!(manifest.files.len(), 5);
    assert_eq!(manifest.bytes, 35 + 200_000 + 9 + 15);
    assert!(
        manifest
            .files
            .iter()
            .all(|f| f.path.starts_with("data/") && f.sha256.len() == 64),
        "{manifest:?}"
    );
    let back = unpack(bytes.as_slice(), None, &into.0).unwrap();
    assert_eq!(back, manifest);
    assert_eq!(files(&into.0), files(&from.0));
    assert!(into.0.join("empty").is_dir());
    // One tree gives one archive.
    assert_eq!(packed(&from.0, None).1, bytes);
}

#[test]
fn an_encrypted_archive_opens_with_the_volumes_key_only() {
    let (from, into) = (Scratch::new("from"), Scratch::new("into"));
    tree(&from.0);
    let (manifest, bytes) = packed(&from.0, Some(KEY));
    assert_eq!(manifest.format, FORMAT_ENCRYPTED);
    assert!(bytes.starts_with(b"age-encryption.org/v1"));
    let marker = b"the marker of the volume's own data";
    assert!(!bytes.windows(marker.len()).any(|w| w == marker));
    // Neither another key nor none opens it.
    let wrong = unpack(bytes.as_slice(), Some("another key"), &into.0).unwrap_err();
    assert!(wrong.to_string().contains("does not open it"), "{wrong}");
    assert!(unpack(bytes.as_slice(), None, &into.0).is_err());
    assert_eq!(files(&into.0), [] as [(String, Vec<u8>); 0]);
    assert_eq!(
        unpack(bytes.as_slice(), Some(KEY), &into.0).unwrap(),
        manifest
    );
    assert_eq!(files(&into.0), files(&from.0));
}

#[test]
fn a_cut_or_flipped_encrypted_archive_is_refused() {
    let from = Scratch::new("from");
    tree(&from.0);
    let (_, bytes) = packed(&from.0, Some(KEY));
    let cut = &bytes[..bytes.len() - 100];
    assert!(unpack(cut, Some(KEY), &Scratch::new("cut").0).is_err());
    for at in [bytes.len() / 3, bytes.len() / 2, bytes.len() - 20] {
        let mut flipped = bytes.clone();
        flipped[at] ^= 0x01;
        assert!(
            unpack(flipped.as_slice(), Some(KEY), &Scratch::new("flip").0).is_err(),
            "a flipped byte at {at}"
        );
    }
}

/// The tar inside a plain archive.
fn tar_of(bytes: &[u8]) -> Vec<u8> {
    let mut tar = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(bytes)
        .unwrap()
        .read_to_end(&mut tar)
        .unwrap();
    tar
}

fn zstd(tar: &[u8]) -> Vec<u8> {
    ruzstd::encoding::compress_to_vec(tar, ruzstd::encoding::CompressionLevel::Fastest)
}

#[test]
fn a_file_that_does_not_match_the_manifest_is_refused() {
    let from = Scratch::new("from");
    tree(&from.0);
    let (_, bytes) = packed(&from.0, None);
    let mut tar = tar_of(&bytes);
    let marker = b"the marker";
    let at = tar.windows(marker.len()).position(|w| w == marker).unwrap();
    tar[at] = b'T';
    let into = Scratch::new("into");
    let refused = unpack(zstd(&tar).as_slice(), None, &into.0).unwrap_err();
    assert!(
        refused.to_string().contains("does not match its manifest"),
        "{refused}"
    );
    // A plain archive cut before its manifest is refused too.
    let cut = &tar[..tar.len() / 2];
    assert!(unpack(zstd(cut).as_slice(), None, &Scratch::new("cut").0).is_err());
}

/// A plain archive built by hand.
fn by_hand(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    build(&mut builder);
    zstd(&builder.into_inner().unwrap())
}

fn file(builder: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    // `append_data` refuses `..`; a hostile archive would not.
    header.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
    header.set_cksum();
    builder.append(&header, data).unwrap();
}

#[test]
fn nothing_is_written_outside_the_directory() {
    let outside = Scratch::new("outside");
    let into = Scratch::new("into");
    for path in ["data/../escaped", "elsewhere/file", "/abs/file"] {
        let bytes = by_hand(|b| file(b, path, b"x"));
        let refused = unpack(bytes.as_slice(), None, &into.0).unwrap_err();
        assert!(refused.to_string().contains("outside"), "{path}: {refused}");
    }
    assert!(fs::read_dir(&outside.0).unwrap().next().is_none());
    assert!(fs::read_dir(&into.0).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn nothing_is_written_through_a_link() {
    let outside = Scratch::new("outside");
    let into = Scratch::new("into");
    let bytes = by_hand(|b| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        b.append_link(&mut header, "data/link", &outside.0).unwrap();
        file(b, "data/link/planted", b"x");
    });
    let refused = unpack(bytes.as_slice(), None, &into.0).unwrap_err();
    assert!(refused.to_string().contains("not a directory"), "{refused}");
    assert!(!outside.0.join("planted").exists());
}

#[cfg(unix)]
#[test]
fn links_modes_and_odd_files_round_trip() {
    use std::os::unix::fs::PermissionsExt as _;
    let (from, into) = (Scratch::new("from"), Scratch::new("into"));
    tree(&from.0);
    std::os::unix::fs::symlink("db/base.dat", from.0.join("current")).unwrap();
    fs::set_permissions(from.0.join("zero"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(from.0.join("empty"), fs::Permissions::from_mode(0o555)).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(from.0.join("sock")).unwrap();
    let (manifest, bytes) = packed(&from.0, None);
    drop(socket);
    assert_eq!(manifest.skipped, 1);
    unpack(bytes.as_slice(), None, &into.0).unwrap();
    assert_eq!(
        fs::read_link(into.0.join("current")).unwrap(),
        Path::new("db/base.dat")
    );
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&into.0.join("zero")), 0o600);
    assert_eq!(mode(&into.0.join("empty")), 0o555);
    assert!(!into.0.join("sock").exists());
    fs::set_permissions(into.0.join("empty"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(from.0.join("empty"), fs::Permissions::from_mode(0o755)).unwrap();
}

/// The volume is packed while its writers run, so an entry can be swapped between the listing
/// and its read. On Linux what is there now is stored as what it is, never followed or opened:
/// a pinned directory keeps listing its own entries after its path is made a link to outside, a
/// directory swapped for such a link is that link, and a FIFO swapped in for a file is counted
/// (an open would block).
#[cfg(target_os = "linux")]
#[test]
fn an_entry_swapped_while_it_is_packed_is_never_followed_or_opened() {
    let (from, outside) = (Scratch::new("swap"), Scratch::new("outside"));
    fs::create_dir(from.0.join("d")).unwrap();
    fs::write(from.0.join("d/mine"), "the volume's").unwrap();
    fs::create_dir(from.0.join("e")).unwrap();
    fs::write(from.0.join("f"), "mine").unwrap();
    fs::write(outside.0.join("secret"), "the host's").unwrap();
    let (root, _) = Dir::root(&from.0).unwrap();
    assert_eq!(root.names().unwrap(), ["d", "e", "f"]);
    let Some(Node::Dir(d, _)) = root.child(OsStr::new("d")).unwrap() else {
        panic!("`d` is a directory")
    };

    // Swapped after the listing, as a writer of the volume could.
    fs::rename(from.0.join("d"), from.0.join("d-moved")).unwrap();
    std::os::unix::fs::symlink(&outside.0, from.0.join("d")).unwrap();
    fs::remove_dir(from.0.join("e")).unwrap();
    std::os::unix::fs::symlink(&outside.0, from.0.join("e")).unwrap();
    fs::remove_file(from.0.join("f")).unwrap();
    nix::unistd::mkfifo(&from.0.join("f"), nix::sys::stat::Mode::S_IRWXU).unwrap();

    assert_eq!(d.names().unwrap(), ["mine"], "the pinned `d`, not the link");
    match root.child(OsStr::new("e")).unwrap() {
        Some(Node::Link(target, _)) => assert_eq!(target, outside.0),
        _ => panic!("`e` is a link now, stored as one"),
    }
    assert!(matches!(
        root.child(OsStr::new("f")).unwrap(),
        Some(Node::Other)
    ));
    assert!(root.child(OsStr::new("gone")).unwrap().is_none());
}

/// A restore runs as root, and something could still write the volume meanwhile. On Linux an
/// unpack writes through the directories it pinned: one swapped for a link to outside after it
/// was reached still takes the entry (nothing lands outside), and reached again it is refused.
#[cfg(target_os = "linux")]
#[test]
fn an_unpack_never_writes_through_a_link_swapped_in() {
    let (into, outside) = (Scratch::new("into"), Scratch::new("outside"));
    fs::create_dir(into.0.join("a")).unwrap();
    let (root, _) = Dir::root(&into.0).unwrap();
    let mut parents = Parents {
        root: &root,
        last: None,
    };
    let a = parents.get(Path::new("a")).unwrap();

    // Swapped after it was reached.
    fs::rename(into.0.join("a"), into.0.join("a-moved")).unwrap();
    std::os::unix::fs::symlink(&outside.0, into.0.join("a")).unwrap();
    fs::write(a.at(OsStr::new("f")), "x").unwrap();
    assert!(into.0.join("a-moved/f").exists());
    assert!(!outside.0.join("f").exists());

    let Err(refused) = (Parents {
        root: &root,
        last: None,
    })
    .get(Path::new("a"))
    .map(|_| ()) else {
        panic!("the link is refused")
    };
    assert!(refused.to_string().contains("not a directory"), "{refused}");
}

#[test]
fn it_unpacks_only_into_an_empty_directory() {
    let (from, into) = (Scratch::new("from"), Scratch::new("into"));
    tree(&from.0);
    fs::write(into.0.join("left"), "over").unwrap();
    let refused = unpack(packed(&from.0, None).1.as_slice(), None, &into.0).unwrap_err();
    assert!(refused.to_string().contains("not empty"), "{refused}");
    assert_eq!(fs::read_to_string(into.0.join("left")).unwrap(), "over");
}

/// An output that fails after `left` bytes.
struct Failing {
    left: usize,
}

impl Write for Failing {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.left < data.len() {
            return Err(io::Error::other("the disk is full"));
        }
        self.left -= data.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failing_output_fails_the_pack_without_a_panic() {
    let from = Scratch::new("from");
    tree(&from.0);
    for key in [None, Some(KEY)] {
        let Err(failed) = pack(&from.0, key, Failing { left: 100 }) else {
            panic!("a full disk is a failure")
        };
        assert!(failed.to_string().contains("the disk is full"), "{failed}");
    }
    let refused = pack(&from.0.join("zero"), None, Vec::new()).unwrap_err();
    assert!(refused.to_string().contains("not a directory"), "{refused}");
}

const NEXT: &str = "the-next-key-of-a-rotation-also-512-random-bits";

#[test]
fn a_rekeyed_archive_opens_with_the_next_key_only() {
    let (from, into) = (Scratch::new("from"), Scratch::new("into"));
    tree(&from.0);
    let (manifest, bytes) = packed(&from.0, Some(KEY));
    assert!(opens(bytes.as_slice(), KEY));
    assert!(!opens(bytes.as_slice(), NEXT));
    let rekeyed = rekey(bytes.as_slice(), KEY, NEXT, Vec::new()).unwrap();
    assert!(opens(rekeyed.as_slice(), NEXT));
    assert!(!opens(rekeyed.as_slice(), KEY));
    assert_eq!(
        unpack(rekeyed.as_slice(), Some(NEXT), &into.0).unwrap(),
        manifest
    );
    assert_eq!(files(&into.0), files(&from.0));
    // Not with a key that does not open it, nor a cut archive, nor a plain one.
    let wrong = rekey(bytes.as_slice(), NEXT, KEY, Vec::new()).unwrap_err();
    assert!(wrong.to_string().contains("does not open it"), "{wrong}");
    assert!(rekey(&bytes[..bytes.len() - 100], KEY, NEXT, Vec::new()).is_err());
    let plain = packed(&from.0, None).1;
    assert!(!opens(plain.as_slice(), KEY));
    assert!(rekey(plain.as_slice(), KEY, NEXT, Vec::new()).is_err());
}

#[test]
fn an_emptied_directory_stays_and_takes_an_archive() {
    let (from, dir) = (Scratch::new("from"), Scratch::new("emptied"));
    tree(&from.0);
    tree(&dir.0);
    fs::write(dir.0.join("db/base.dat"), "a later change").unwrap();
    empty(&dir.0).unwrap();
    assert!(dir.0.is_dir());
    assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
    unpack(packed(&from.0, None).1.as_slice(), None, &dir.0).unwrap();
    assert_eq!(files(&dir.0), files(&from.0));
    assert!(empty(&dir.0.join("nothing")).is_err());
}

#[cfg(unix)]
#[test]
fn emptying_follows_no_link() {
    let (dir, outside) = (Scratch::new("emptied"), Scratch::new("outside"));
    fs::write(outside.0.join("kept"), "x").unwrap();
    std::os::unix::fs::symlink(&outside.0, dir.0.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.0.join("kept"), dir.0.join("file_link")).unwrap();
    empty(&dir.0).unwrap();
    assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
    assert_eq!(fs::read_to_string(outside.0.join("kept")).unwrap(), "x");
}
