//! The helper's operations against a fake host (any platform), and once against the real one
//! (Linux, privileged, `EVER_ONE_HELPER_IT=1`).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use super::{
    HelperAnswer, HelperOp, Host, KeyFiles, Keys, MIB, NEEDS_KEY, NO_REFLINK, SystemHost,
    answer_line, needs_key, run, run_with,
};

/// A host that keeps files, loop devices and mounts in memory and records what ran.
#[derive(Default)]
struct FakeHost {
    files: RefCell<BTreeMap<String, u64>>,
    /// Loop device → image.
    loops: RefCell<BTreeMap<String, String>>,
    /// Mount point → device.
    mounts: RefCell<BTreeMap<String, String>>,
    dirs: RefCell<BTreeSet<String>>,
    calls: RefCell<Vec<String>>,
    /// A program that fails when run.
    failing: Option<&'static str>,
    /// Encrypted images and the keys their slots hold.
    luks: RefCell<BTreeMap<String, BTreeSet<String>>>,
    /// Key files written, by path; removed with their directory.
    key_files: RefCell<BTreeMap<String, String>>,
    /// Open mappings: name → the device they are on.
    mapped: RefCell<BTreeMap<String, String>>,
}

impl FakeHost {
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.borrow_mut())
    }

    /// A reboot: loop devices, mappings and mounts are gone, files stay.
    fn reboot(&self) {
        self.loops.borrow_mut().clear();
        self.mounts.borrow_mut().clear();
        self.mapped.borrow_mut().clear();
    }

    /// The image behind `device`: a loop device's file, or the file itself.
    fn image_of(&self, device: &str) -> String {
        self.loops
            .borrow()
            .get(device)
            .cloned()
            .unwrap_or_else(|| device.to_owned())
    }

    /// `cryptsetup` on the in-memory key slots: its verb, its `--key-file` and its other
    /// arguments, the way the helper passes them.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per `cryptsetup` verb the helper runs, as the real tool answers it"
    )]
    fn cryptsetup(&self, args: &[&str]) -> Result<String, String> {
        let mut key_file = None;
        let mut positional = Vec::new();
        let mut test = false;
        let mut i = 0;
        while i < args.len() {
            match args[i] {
                "--key-file" => {
                    key_file = args.get(i + 1).copied();
                    i += 2;
                }
                "--type" | "--pbkdf" | "--pbkdf-force-iterations" | "--active-name" => i += 2,
                "--test-passphrase" => {
                    test = true;
                    i += 1;
                }
                a if a.starts_with('-') => i += 1,
                a => {
                    positional.push(a);
                    i += 1;
                }
            }
        }
        let key_of = |file: &str| {
            self.key_files
                .borrow()
                .get(file)
                .cloned()
                .unwrap_or_default()
        };
        // A LUKS header is read through the image file or its loop device.
        let holds = |device: &str, file: &str| {
            self.luks
                .borrow()
                .get(&self.image_of(device))
                .is_some_and(|slots| slots.contains(&key_of(file)))
        };
        let no_key = || Err("No key available with this passphrase.".to_owned());
        let given = key_file.unwrap_or_default();
        match positional.as_slice() {
            ["luksFormat", device] => {
                self.luks
                    .borrow_mut()
                    .insert(self.image_of(device), BTreeSet::from([key_of(given)]));
                Ok(String::new())
            }
            ["open", device] if test => {
                if holds(&self.image_of(device), given) {
                    Ok(String::new())
                } else {
                    no_key()
                }
            }
            ["open", device, name] => {
                if !holds(&self.image_of(device), given) {
                    return no_key();
                }
                self.mapped
                    .borrow_mut()
                    .insert((*name).to_owned(), (*device).to_owned());
                Ok(String::new())
            }
            ["status", name] => self.mapped.borrow().get(*name).map_or_else(
                || Err(format!("/dev/mapper/{name} is inactive.")),
                |device| {
                    Ok(format!(
                        "/dev/mapper/{name} is active.\n  type:    LUKS2\n  device:  {device}\n"
                    ))
                },
            ),
            ["close", name] => {
                self.mapped.borrow_mut().remove(*name);
                Ok(String::new())
            }
            ["resize", name] => {
                let device = self.mapped.borrow().get(*name).cloned().unwrap_or_default();
                if holds(&self.image_of(&device), given) {
                    Ok(String::new())
                } else {
                    no_key()
                }
            }
            ["luksAddKey", device, new] => {
                let image = self.image_of(device);
                if !holds(&image, given) {
                    return no_key();
                }
                let key = key_of(new);
                self.luks.borrow_mut().get_mut(&image).unwrap().insert(key);
                Ok(String::new())
            }
            ["luksRemoveKey", device, file] => {
                let key = key_of(file);
                if let Some(slots) = self.luks.borrow_mut().get_mut(&self.image_of(device)) {
                    slots.remove(&key);
                }
                Ok(String::new())
            }
            // As the real one: a block device only (it cannot tell whether a file is in use).
            ["reencrypt", device] if !device.starts_with("/dev/") => {
                Err(format!("{device}: not a block device"))
            }
            ["reencrypt", device] => {
                if holds(&self.image_of(device), given) {
                    Ok(String::new())
                } else {
                    no_key()
                }
            }
            ["luksErase", image] => {
                if let Some(slots) = self.luks.borrow_mut().get_mut(*image) {
                    slots.clear();
                }
                Ok(String::new())
            }
            other => Err(format!("the fake has no `cryptsetup {other:?}`")),
        }
    }
}

impl Host for FakeHost {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        self.calls
            .borrow_mut()
            .push(format!("{program} {}", args.join(" ")));
        if self.failing == Some(program) {
            return Err(format!("`{program}` failed"));
        }
        match (program, args) {
            ("cryptsetup", args) => self.cryptsetup(args),
            ("losetup", ["--noheadings", "--output", "NAME", "-j", image]) => Ok(self
                .loops
                .borrow()
                .iter()
                .filter(|(_, i)| i == image)
                .map(|(d, _)| d.as_str())
                .collect::<Vec<_>>()
                .join("\n")),
            ("losetup", ["--find", "--show", image]) => {
                let device = format!("/dev/loop{}", self.loops.borrow().len());
                self.loops
                    .borrow_mut()
                    .insert(device.clone(), (*image).to_owned());
                Ok(format!("{device}\n"))
            }
            ("losetup", ["-d", device]) => {
                self.loops.borrow_mut().remove(*device);
                Ok(String::new())
            }
            ("mount", ["-o", "discard", device, at]) => {
                self.mounts
                    .borrow_mut()
                    .insert((*at).to_owned(), (*device).to_owned());
                Ok(String::new())
            }
            ("umount", [at]) => {
                self.mounts.borrow_mut().remove(*at);
                Ok(String::new())
            }
            ("cp", ["--reflink=always", from, to]) => {
                let bytes = self
                    .files
                    .borrow()
                    .get(*from)
                    .copied()
                    .ok_or_else(|| format!("cp: `{from}`: no such file"))?;
                self.files.borrow_mut().insert((*to).to_owned(), bytes);
                let slots = self.luks.borrow().get(*from).cloned();
                if let Some(slots) = slots {
                    self.luks.borrow_mut().insert((*to).to_owned(), slots);
                }
                Ok(String::new())
            }
            ("mv", ["-f", from, to]) => {
                let bytes = self
                    .files
                    .borrow_mut()
                    .remove(*from)
                    .ok_or_else(|| format!("mv: `{from}`: no such file"))?;
                self.files.borrow_mut().insert((*to).to_owned(), bytes);
                let slots = self.luks.borrow_mut().remove(*from);
                if let Some(slots) = slots {
                    self.luks.borrow_mut().insert((*to).to_owned(), slots);
                }
                Ok(String::new())
            }
            _ => Ok(String::new()),
        }
    }

    fn size(&self, path: &str) -> Option<u64> {
        self.files.borrow().get(path).copied()
    }

    fn is_luks(&self, path: &str) -> bool {
        self.luks.borrow().contains_key(path)
    }

    fn set_len(&self, path: &str, bytes: u64) -> Result<(), String> {
        self.calls
            .borrow_mut()
            .push(format!("set_len {path} {}", bytes / MIB));
        self.files.borrow_mut().insert(path.to_owned(), bytes);
        Ok(())
    }

    fn mounts(&self) -> String {
        self.mounts
            .borrow()
            .iter()
            .map(|(at, device)| format!("{device} {at} ext4 rw,relatime,discard 0 0"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn mkdir(&self, path: &str) -> Result<(), String> {
        self.dirs.borrow_mut().insert(path.to_owned());
        Ok(())
    }

    fn remove_file(&self, path: &str) -> Result<(), String> {
        self.calls.borrow_mut().push(format!("rm {path}"));
        self.files.borrow_mut().remove(path);
        self.luks.borrow_mut().remove(path);
        Ok(())
    }

    fn remove_dir(&self, path: &str) -> Result<(), String> {
        self.dirs.borrow_mut().remove(path);
        Ok(())
    }

    fn archive(&self, source: &str, to: &str, key: Option<&str>) -> Result<u64, String> {
        self.calls.borrow_mut().push(format!(
            "archive {source} {to} {}",
            key.map_or("plain".to_owned(), |k| format!("under {k}"))
        ));
        if self.failing == Some("archive") {
            return Err(format!("the archive of `{source}`: the disk is full"));
        }
        self.files.borrow_mut().insert(to.to_owned(), 3 * MIB);
        // An encrypted archive's key, kept as an image's slots are.
        if let Some(k) = key {
            self.luks
                .borrow_mut()
                .insert(to.to_owned(), BTreeSet::from([k.to_owned()]));
        }
        Ok(3 * MIB)
    }

    fn unarchive(&self, from: &str, into: &str, key: Option<&str>) -> Result<(), String> {
        self.calls.borrow_mut().push(format!(
            "unarchive {from} {into} {}",
            key.map_or("plain".to_owned(), |k| format!("with {k}"))
        ));
        if self.failing == Some("unarchive") {
            return Err(format!("restoring `{into}`: the disk is full"));
        }
        let sealed = self.luks.borrow().get(from).cloned();
        match (sealed, key) {
            (None, None) => Ok(()),
            (Some(keys), Some(k)) if keys.contains(k) => Ok(()),
            _ => Err(format!(
                "restoring `{into}` from `{from}`: the key does not open it"
            )),
        }
    }

    fn wipe(&self, into: &str) -> Result<(), String> {
        self.calls.borrow_mut().push(format!("wipe {into}"));
        if self.failing == Some("wipe") {
            return Err(format!("emptying `{into}`: an entry could not be removed"));
        }
        Ok(())
    }

    fn archive_opens(&self, file: &str, key: &str) -> bool {
        self.luks
            .borrow()
            .get(file)
            .is_some_and(|keys| keys.contains(key))
    }

    fn rekey_archive(&self, from: &str, to: &str, keys: (&str, &str)) -> Result<(), String> {
        self.calls
            .borrow_mut()
            .push(format!("rekey_archive {from} {to}"));
        if !self.archive_opens(from, keys.0) {
            return Err(format!("rekeying `{from}`: the key does not open it"));
        }
        let bytes = self.files.borrow().get(from).copied().unwrap_or(0);
        self.files.borrow_mut().insert(to.to_owned(), bytes);
        self.luks
            .borrow_mut()
            .insert(to.to_owned(), BTreeSet::from([keys.1.to_owned()]));
        Ok(())
    }

    fn files_in(&self, dir: &str) -> Vec<String> {
        let prefix = format!("{dir}/");
        self.files
            .borrow()
            .keys()
            .filter(|p| {
                p.strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains('/'))
            })
            .cloned()
            .collect()
    }

    fn write_keys(&self, keys: &Keys) -> Result<KeyFiles, String> {
        let dir = "/dev/shm/ever-helper-test".to_owned();
        let mut files = KeyFiles {
            dir: dir.clone(),
            ..KeyFiles::default()
        };
        for (name, key, slot) in [
            ("current", &keys.current, &mut files.current),
            ("next", &keys.next, &mut files.next),
        ] {
            if let Some(key) = key {
                let path = format!("{dir}/{name}");
                self.key_files
                    .borrow_mut()
                    .insert(path.clone(), key.clone());
                *slot = Some(path);
            }
        }
        Ok(files)
    }

    fn forget_keys(&self, files: &KeyFiles) {
        self.key_files
            .borrow_mut()
            .retain(|path, _| !path.starts_with(&files.dir));
    }
}

fn keys(current: &str, next: &str) -> Keys {
    Keys {
        current: Some(current.into()),
        next: Some(next.into()),
    }
}

fn rekey() -> HelperOp {
    HelperOp::Rekey {
        image: IMAGE.into(),
        mountpoint: AT.into(),
    }
}

/// A rotation rekeys the image's native snapshots with it, so each one opens with the next key and
/// no longer with the old one (it stays restorable); a rerun finds them done; a snapshot from
/// before an earlier rotation (no key of this one opens it) is left as it is.
#[test]
fn a_rotation_rekeys_the_images_snapshots_too() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    run(&host, &snapshot("snap_a")).unwrap();
    let old = "/var/lib/ever-one/pools/default/.snapshots/ever-res_v/snap_old.img";
    host.files.borrow_mut().insert(old.to_owned(), 64 * MIB);
    host.luks
        .borrow_mut()
        .insert(old.to_owned(), BTreeSet::from(["k0".to_owned()]));

    run_with(&host, &rekey(), &keys("k1", "k2")).unwrap();
    let slots = |path: &str| host.luks.borrow()[path].clone();
    assert_eq!(slots(IMAGE), BTreeSet::from(["k2".to_owned()]));
    assert_eq!(slots(SNAPSHOT), BTreeSet::from(["k2".to_owned()]));
    assert_eq!(
        slots(old),
        BTreeSet::from(["k0".to_owned()]),
        "left as it is"
    );
    assert!(host.key_files.borrow().is_empty());

    let _ = host.calls();
    run_with(&host, &rekey(), &keys("k1", "k2")).unwrap();
    assert!(
        !host.calls().iter().any(|c| c.contains("luksAddKey")),
        "a rerun finds them done"
    );
}

/// Decision 21 / A-H13-5 on the helper: a rekey adds the next key and removes the current one,
/// so the old key no longer opens the image and the new one does; the key files go afterwards.
/// A rotation that stopped half-way (the next key added, the old one still there) is finished by
/// running it again, and one that ended changes nothing.
#[test]
fn a_rekey_replaces_the_key_slot_and_finishes_what_it_started() {
    let host = FakeHost::default();
    host.luks
        .borrow_mut()
        .insert(IMAGE.into(), BTreeSet::from(["k1".to_owned()]));
    run_with(&host, &rekey(), &keys("k1", "k2")).unwrap();
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k2".to_owned()]));
    assert!(host.key_files.borrow().is_empty(), "no key file is left");
    let calls = host.calls();
    assert!(
        calls.iter().any(|c| c.starts_with("cryptsetup luksAddKey"))
            && calls
                .iter()
                .any(|c| c.starts_with("cryptsetup luksRemoveKey")),
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|c| !c.contains("k1") && !c.contains("k2")),
        "keys go in files, never in a command line: {calls:?}"
    );

    // Half-way: both keys open it. The rerun only removes the old one.
    host.luks.borrow_mut().insert(
        IMAGE.into(),
        BTreeSet::from(["k2".to_owned(), "k3".to_owned()]),
    );
    run_with(&host, &rekey(), &keys("k2", "k3")).unwrap();
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k3".to_owned()]));
    assert!(
        !host
            .calls()
            .iter()
            .any(|c| c.starts_with("cryptsetup luksAddKey"))
    );

    // Ended: nothing to do.
    run_with(&host, &rekey(), &keys("k2", "k3")).unwrap();
    let calls = host.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("luksAddKey") || c.contains("luksRemoveKey")),
        "{calls:?}"
    );
}

/// A re-encryption runs `cryptsetup reencrypt` with the current key on the image's loop device
/// (attached for the step, detached after), then rotates the slot; replayed once it has finished,
/// it re-encrypts nothing again and succeeds. A rotation without both keys, or of an image that
/// is not encrypted, is refused before any key is written; a wrong current key fails and leaves
/// no key file.
#[test]
fn a_reencryption_and_what_a_rotation_refuses() {
    let host = FakeHost::default();
    host.luks
        .borrow_mut()
        .insert(IMAGE.into(), BTreeSet::from(["k1".to_owned()]));
    let reencrypt = HelperOp::Reencrypt {
        image: IMAGE.into(),
        mountpoint: AT.into(),
    };
    run_with(&host, &reencrypt, &keys("k1", "k2")).unwrap();
    let calls = host.calls();
    assert!(
        calls.contains(
            &"cryptsetup reencrypt -q --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /dev/shm/ever-helper-test/current /dev/loop0"
                .to_owned()
        ),
        "{calls:?}"
    );
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k2".to_owned()]));
    assert!(
        host.loops.borrow().is_empty(),
        "the loop device it attached is detached"
    );

    // Replayed after it finished (the old key retired): nothing is re-encrypted again.
    run_with(&host, &reencrypt, &keys("k1", "k2")).unwrap();
    let calls = host.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("reencrypt") || c.contains("luksAddKey")),
        "{calls:?}"
    );
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k2".to_owned()]));

    let missing = run_with(
        &host,
        &rekey(),
        &Keys {
            current: Some("k2".into()),
            next: None,
        },
    )
    .unwrap_err();
    assert!(missing.contains("the next one"), "{missing}");
    assert!(run(&host, &rekey()).is_err(), "no keys at all");

    let plain = FakeHost::default();
    let refused = run_with(&plain, &rekey(), &keys("a", "b")).unwrap_err();
    assert!(refused.contains("not encrypted"), "{refused}");
    assert!(plain.key_files.borrow().is_empty());

    let wrong = run_with(&host, &rekey(), &keys("not-the-key", "k3")).unwrap_err();
    assert!(wrong.contains("No key available"), "{wrong}");
    assert!(host.key_files.borrow().is_empty(), "no key file is left");
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k2".to_owned()]));
    assert!(format!("{:?}", keys("k1", "k2")).contains("<redacted>"));
}

const IMAGE: &str = "/var/lib/ever-one/pools/default/ever-res_v.img";
const AT: &str = "/var/lib/ever-one/volumes/res_v";

fn create(size_mib: u64) -> HelperOp {
    HelperOp::Create {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        size_mib,
        encrypted: false,
    }
}

fn create_encrypted(size_mib: u64) -> HelperOp {
    HelperOp::Create {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        size_mib,
        encrypted: true,
    }
}

fn key(k: &str) -> Keys {
    Keys {
        current: Some(k.into()),
        next: None,
    }
}

const MAPPED: &str = "/dev/mapper/ever-res_v";

/// Decision 19: a new encrypted volume is LUKS2 on its loop device, formatted with
/// its key (PBKDF2: the key is random), opened as `ever-<id>` with discards passed down, ext4 on
/// the mapping, which is what is mounted and answered; the key is only ever in a file, gone
/// afterwards. Without a key nothing is made.
#[test]
fn an_encrypted_volume_is_luks2_under_its_filesystem() {
    let host = FakeHost::default();
    let refused = run(&host, &create_encrypted(64)).unwrap_err();
    assert!(refused.contains("made with its key"), "{refused}");
    assert!(host.calls().is_empty() && host.size(IMAGE).is_none());

    let answer = run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    let calls = host.calls();
    let key_file = "/dev/shm/ever-helper-test/current";
    assert_eq!(
        calls,
        [
            format!("set_len {IMAGE} 64"),
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            format!("losetup --find --show {IMAGE}"),
            format!(
                "cryptsetup luksFormat --type luks2 -q --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file {key_file} /dev/loop0"
            ),
            format!(
                "cryptsetup open --type luks2 --allow-discards --key-file {key_file} /dev/loop0 ever-res_v"
            ),
            format!("mkfs.ext4 -q -F -m 0 -E lazy_itable_init=1,lazy_journal_init=1 {MAPPED}"),
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            "cryptsetup status ever-res_v".to_owned(),
            format!("mount -o discard {MAPPED} {AT}"),
        ]
    );
    assert!(calls.iter().all(|c| !c.contains("k1")), "{calls:?}");
    assert!(host.key_files.borrow().is_empty(), "no key file is left");
    assert_eq!(
        answer,
        HelperAnswer {
            device: Some(MAPPED.into()),
            loop_device: Some("/dev/loop0".into()),
            mountpoint: Some(AT.into()),
            size_mib: 64,
            created: true,
            snapshot: None,
        }
    );
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k1".to_owned()]));

    // Again: open already, nothing to do; never formatted again.
    let again = run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    assert!(!again.created);
    let calls = host.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("luksFormat") || c.starts_with("mkfs") || c.starts_with("mount")),
        "{calls:?}"
    );

    // The volume's encryption is what it was made with.
    let plain = run(&host, &create(64)).unwrap_err();
    assert!(plain.contains("there encrypted"), "{plain}");
    let other = FakeHost::default();
    run(&other, &create(64)).unwrap();
    let encrypted = run_with(&other, &create_encrypted(64), &key("k1")).unwrap_err();
    assert!(encrypted.contains("there unencrypted"), "{encrypted}");
}

/// After a reboot an encrypted image opens only with its key: without one the helper says
/// [`NEEDS_KEY`] (the agent holds it `locked`), with a wrong one `cryptsetup` refuses, and during a
/// rotation whose old slot is gone the next key opens it. Nothing is mounted until it is open.
#[test]
fn an_encrypted_image_opens_only_with_its_key() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    host.reboot();
    let _ = host.calls();
    let open = HelperOp::Open {
        image: IMAGE.into(),
        mountpoint: AT.into(),
    };

    let locked = run(&host, &open).unwrap_err();
    assert!(needs_key(&locked) && locked.contains(NEEDS_KEY), "{locked}");
    let wrong = run_with(&host, &open, &key("k0")).unwrap_err();
    assert!(wrong.contains("No key available"), "{wrong}");
    assert!(host.mounts.borrow().is_empty() && host.key_files.borrow().is_empty());

    // A rotation under way: the slot now holds only the next key.
    host.luks
        .borrow_mut()
        .insert(IMAGE.into(), BTreeSet::from(["k2".to_owned()]));
    let opened = run_with(
        &host,
        &open,
        &Keys {
            current: Some("k1".into()),
            next: Some("k2".into()),
        },
    )
    .unwrap();
    assert_eq!(opened.device.as_deref(), Some(MAPPED));
    assert_eq!(host.mounts.borrow()[AT], MAPPED);
    assert!(host.key_files.borrow().is_empty());
}

/// An encrypted image grows online (the file, the loop device, the mapping with its key, then
/// the filesystem on it); close unmounts it, closes the mapping and detaches the loop device;
/// delete wipes its key slots before it removes the file.
#[test]
fn an_encrypted_image_grows_closes_and_is_wiped_on_delete() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    let _ = host.calls();

    let without = run(&host, &grow(128)).unwrap_err();
    assert!(needs_key(&without), "{without}");
    let _ = host.calls();
    let grown = run_with(&host, &grow(128), &key("k1")).unwrap();
    assert_eq!(grown.size_mib, 128);
    let calls = host.calls();
    assert_eq!(
        &calls[calls.len() - 3..],
        [
            "losetup -c /dev/loop0".to_owned(),
            "cryptsetup resize --key-file /dev/shm/ever-helper-test/current ever-res_v".to_owned(),
            format!("resize2fs {MAPPED}"),
        ]
    );

    // A grow that stopped after the file grew: its retry, at the size the file already has,
    // resizes the device, the mapping and the filesystem without growing the file again.
    host.set_len(IMAGE, 192 * MIB).unwrap();
    let _ = host.calls();
    let unkeyed = run(&host, &grow(192)).unwrap_err();
    assert!(needs_key(&unkeyed), "{unkeyed}");
    let _ = host.calls();
    assert_eq!(
        run_with(&host, &grow(192), &key("k1")).unwrap().size_mib,
        192
    );
    let calls = host.calls();
    assert!(!calls.iter().any(|c| c.starts_with("set_len")), "{calls:?}");
    assert_eq!(
        &calls[calls.len() - 3..],
        [
            "losetup -c /dev/loop0".to_owned(),
            "cryptsetup resize --key-file /dev/shm/ever-helper-test/current ever-res_v".to_owned(),
            format!("resize2fs {MAPPED}"),
        ]
    );

    run(&host, &close()).unwrap();
    assert_eq!(
        host.calls(),
        [
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            "cryptsetup status ever-res_v".to_owned(),
            format!("umount {AT}"),
            "cryptsetup close ever-res_v".to_owned(),
            "losetup -d /dev/loop0".to_owned(),
        ]
    );
    assert!(host.mapped.borrow().is_empty() && host.loops.borrow().is_empty());

    run(
        &host,
        &HelperOp::Delete {
            image: IMAGE.into(),
            mountpoint: AT.into(),
        },
    )
    .unwrap();
    let calls = host.calls();
    let erase = calls
        .iter()
        .position(|c| c == &format!("cryptsetup luksErase -q {IMAGE}"));
    let removed = calls.iter().position(|c| c == &format!("rm {IMAGE}"));
    assert!(erase.is_some() && erase < removed, "{calls:?}");
    assert_eq!(host.size(IMAGE), None);
}

/// A rotation of an open image works on its loop device (the one device `cryptsetup` locks), and
/// a re-encryption of an open image names the mapping, so it runs online.
#[test]
fn a_rotation_of_an_open_image_runs_online() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    let _ = host.calls();
    run_with(
        &host,
        &HelperOp::Reencrypt {
            image: IMAGE.into(),
            mountpoint: AT.into(),
        },
        &keys("k1", "k2"),
    )
    .unwrap();
    let calls = host.calls();
    assert!(
        calls.contains(
            &"cryptsetup reencrypt -q --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /dev/shm/ever-helper-test/current --active-name ever-res_v /dev/loop0"
                .to_owned()
        ),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("cryptsetup luksAddKey") && c.contains("/dev/loop0")),
        "{calls:?}"
    );
    assert_eq!(host.luks.borrow()[IMAGE], BTreeSet::from(["k2".to_owned()]));
    assert_eq!(host.mounts.borrow()[AT], MAPPED, "still mounted");
}

fn snapshot(id: &str) -> HelperOp {
    HelperOp::Snapshot {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        snapshot: id.into(),
    }
}

const SNAPSHOT: &str = "/var/lib/ever-one/pools/default/.snapshots/ever-res_v/snap_a.img";

/// Decision 25's `native` snapshot: the image copied by reference to the pool's `.snapshots/`,
/// with its mounted filesystem frozen for the copy and thawed after, through a `.partial` file
/// renamed when whole; asked again, the snapshot that is there is answered without a copy; an
/// encrypted image's copy is still LUKS; delete removes it, and again is fine.
#[test]
fn a_native_snapshot_is_a_copy_by_reference_of_the_frozen_image() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    let _ = host.calls();

    let taken = run(&host, &snapshot("snap_a")).unwrap();
    assert_eq!(
        (taken.snapshot.as_deref(), taken.created, taken.size_mib),
        (Some(SNAPSHOT), true, 64)
    );
    let partial = format!("{SNAPSHOT}.partial");
    let calls = host.calls();
    assert_eq!(
        &calls[calls.len() - 4..],
        [
            format!("fsfreeze --freeze {AT}"),
            format!("cp --reflink=always {IMAGE} {partial}"),
            format!("fsfreeze --unfreeze {AT}"),
            format!("mv -f {partial} {SNAPSHOT}"),
        ]
    );
    assert!(
        host.is_luks(SNAPSHOT),
        "an encrypted image's snapshot stays encrypted"
    );
    assert!(host.size(&partial).is_none());

    let again = run(&host, &snapshot("snap_a")).unwrap();
    assert!(!again.created && again.snapshot.as_deref() == Some(SNAPSHOT));
    assert!(!host.calls().iter().any(|c| c.starts_with("cp ")));

    let delete = HelperOp::DeleteSnapshot {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        snapshot: "snap_a".into(),
    };
    run(&host, &delete).unwrap();
    assert!(host.size(SNAPSHOT).is_none());
    run(&host, &delete).unwrap();

    let bad = run(&host, &snapshot("../etc")).unwrap_err();
    assert!(bad.contains("is not a snapshot id"), "{bad}");
}

/// Decision 26 into the same volume: the image is closed, its snapshot copied by reference to a
/// `.restoring` file and renamed over it, so the image is the snapshot (an encrypted one still
/// LUKS, with the slots it had then); a snapshot that is not there is refused before anything is
/// closed.
#[test]
fn a_restore_puts_the_snapshot_in_place_of_the_closed_image() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    run(&host, &snapshot("snap_a")).unwrap();
    let _ = host.calls();
    let restore = |id: &str| HelperOp::Restore {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        snapshot: id.into(),
    };

    let missing = run(&host, &restore("snap_b")).unwrap_err();
    assert!(missing.contains("no snapshot `snap_b`"), "{missing}");
    assert!(host.calls().iter().all(|c| !c.starts_with("umount")));

    run(&host, &restore("snap_a")).unwrap();
    let calls = host.calls();
    let restoring = format!("{IMAGE}.restoring");
    assert!(calls.contains(&format!("umount {AT}")), "{calls:?}");
    assert_eq!(
        &calls[calls.len() - 2..],
        [
            format!("cp --reflink=always {SNAPSHOT} {restoring}"),
            format!("mv -f {restoring} {IMAGE}"),
        ]
    );
    assert!(
        host.mounts.borrow().get(AT).is_none(),
        "the caller opens it again"
    );
    assert!(host.is_luks(IMAGE) && host.size(SNAPSHOT).is_some());
    assert!(host.size(&restoring).is_none());
}

/// A pool that cannot copy by reference refuses a native snapshot in words the agent recognises,
/// leaves no partial file, and thaws the filesystem it froze; a closed image is copied unfrozen.
#[test]
fn without_a_reflink_the_snapshot_is_refused_and_the_filesystem_thawed() {
    let host = FakeHost {
        failing: Some("cp"),
        ..FakeHost::default()
    };
    run(&host, &create(64)).unwrap();
    let _ = host.calls();
    let refused = run(&host, &snapshot("snap_a")).unwrap_err();
    assert!(refused.contains(NO_REFLINK), "{refused}");
    let calls = host.calls();
    assert!(
        calls.contains(&format!("fsfreeze --unfreeze {AT}")),
        "{calls:?}"
    );
    assert!(host.size(&format!("{SNAPSHOT}.partial")).is_none());
    assert!(host.size(SNAPSHOT).is_none());

    let closed = FakeHost::default();
    run(&closed, &create(64)).unwrap();
    run(&closed, &close()).unwrap();
    let _ = closed.calls();
    run(&closed, &snapshot("snap_a")).unwrap();
    assert!(!closed.calls().iter().any(|c| c.starts_with("fsfreeze")));
}

const POOL: &str = "/var/lib/ever-one/pools/default";

const ARCHIVED: &str = "/var/lib/ever-one/pools/default/.snapshots/ever-res_v/snap_a.tar.zst";

/// A `dir` volume's data, as the engine keeps it.
const DATA: &str = "/var/lib/docker/volumes/ever-res_v/_data";

fn archive(source: &str, mounted: bool, id: &str) -> HelperOp {
    HelperOp::Archive {
        pool: POOL.into(),
        name: "ever-res_v".into(),
        source: source.into(),
        mounted,
        snapshot: id.into(),
    }
}

/// Decision 25's `archive` snapshot: the tree packed to a `.partial` file in the
/// pool's `.snapshots/`, renamed when whole; asked again, the archive that is there is answered
/// without packing; an encrypted image's mount point is archived under its key, and only while it
/// is mounted; deleting removes it, again is fine, and an image's snapshot delete removes its
/// archive too.
#[test]
fn an_archive_is_packed_whole_then_renamed() {
    let host = FakeHost::default();
    let taken = run(&host, &archive(DATA, false, "snap_a")).unwrap();
    assert_eq!(
        (taken.snapshot.as_deref(), taken.created, taken.size_mib),
        (Some(ARCHIVED), true, 3)
    );
    let partial = format!("{ARCHIVED}.partial");
    let calls = host.calls();
    assert_eq!(
        &calls[calls.len() - 2..],
        [
            format!("archive {DATA} {partial} plain"),
            format!("mv -f {partial} {ARCHIVED}"),
        ]
    );
    assert!(host.size(&partial).is_none());
    let again = run(&host, &archive(DATA, false, "snap_a")).unwrap();
    assert!(!again.created && again.snapshot.as_deref() == Some(ARCHIVED));
    assert!(!host.calls().iter().any(|c| c.starts_with("archive ")));

    // An encrypted image's tree, under its current key, while it is open only.
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    let _ = host.calls();
    let archived_b = ARCHIVED.replace("snap_a", "snap_b");
    run_with(&host, &archive(AT, true, "snap_b"), &key("k1")).unwrap();
    assert!(
        host.calls()
            .contains(&format!("archive {AT} {archived_b}.partial under k1"))
    );
    run(&host, &close()).unwrap();
    let closed = run_with(&host, &archive(AT, true, "snap_c"), &key("k1")).unwrap_err();
    assert!(
        closed.contains("is archived only while it is open"),
        "{closed}"
    );

    let delete = HelperOp::DeleteArchive {
        pool: POOL.into(),
        name: "ever-res_v".into(),
        snapshot: "snap_a".into(),
    };
    run(&host, &delete).unwrap();
    assert!(host.size(ARCHIVED).is_none());
    run(&host, &delete).unwrap();
    let image_delete = HelperOp::DeleteSnapshot {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        snapshot: "snap_b".into(),
    };
    run(&host, &image_delete).unwrap();
    assert!(host.size(&archived_b).is_none());

    for (op, why) in [
        (archive(DATA, false, "../etc"), "is not a snapshot id"),
        (archive("data", false, "snap_a"), "is not an absolute path"),
        (
            HelperOp::Archive {
                pool: POOL.into(),
                name: "../ever".into(),
                source: DATA.into(),
                mounted: false,
                snapshot: "snap_a".into(),
            },
            "is not a volume's engine name",
        ),
    ] {
        let refused = run(&host, &op).unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }
}

/// A failed pack leaves no file behind: neither the archive nor its `.partial`.
#[test]
fn a_failed_archive_leaves_nothing() {
    let host = FakeHost {
        failing: Some("archive"),
        ..FakeHost::default()
    };
    let failed = run(&host, &archive(DATA, false, "snap_a")).unwrap_err();
    assert!(failed.contains("the disk is full"), "{failed}");
    assert!(host.size(ARCHIVED).is_none());
    assert!(host.size(&format!("{ARCHIVED}.partial")).is_none());
}

fn grow(size_mib: u64) -> HelperOp {
    HelperOp::Grow {
        image: IMAGE.into(),
        mountpoint: AT.into(),
        size_mib,
    }
}

fn close() -> HelperOp {
    HelperOp::Close {
        image: IMAGE.into(),
        mountpoint: AT.into(),
    }
}

/// Decision 6: a new volume is a sparse file of its size, ext4 on it, a loop device, mounted with
/// `discard`; the answer says where.
#[test]
fn create_makes_the_file_formats_attaches_and_mounts_it() {
    let host = FakeHost::default();
    let answer = run(&host, &create(64)).unwrap();
    assert_eq!(
        host.calls(),
        [
            format!("set_len {IMAGE} 64"),
            format!("mkfs.ext4 -q -F -m 0 -E lazy_itable_init=1,lazy_journal_init=1 {IMAGE}"),
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            format!("losetup --find --show {IMAGE}"),
            format!("mount -o discard /dev/loop0 {AT}"),
        ]
    );
    assert_eq!(
        answer,
        HelperAnswer {
            device: Some("/dev/loop0".into()),
            loop_device: None,
            mountpoint: Some(AT.into()),
            size_mib: 64,
            created: true,
            snapshot: None,
        }
    );
    assert!(host.dirs.borrow().contains(AT));
}

/// A retry, or a reboot, finds the file and opens it: never formatted again (the data stays),
/// and nothing attached or mounted twice.
#[test]
fn create_again_opens_what_is_there_and_never_formats_it() {
    let host = FakeHost::default();
    run(&host, &create(64)).unwrap();
    let _ = host.calls();

    let again = run(&host, &create(64)).unwrap();
    assert!(!again.created);
    assert_eq!(
        host.calls(),
        [format!("losetup --noheadings --output NAME -j {IMAGE}")],
        "already attached and mounted: nothing to do"
    );

    host.reboot();
    let after = run(&host, &create(64)).unwrap();
    assert!(!after.created);
    let calls = host.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("mkfs") || c.starts_with("set_len")),
        "{calls:?}"
    );
    assert!(calls.iter().any(|c| c.starts_with("mount ")), "{calls:?}");
    assert_eq!(after.device.as_deref(), Some("/dev/loop0"));
}

/// A file whose format failed is not left to be taken for the volume next time.
#[test]
fn a_failed_format_leaves_no_file() {
    let host = FakeHost {
        failing: Some("mkfs.ext4"),
        ..FakeHost::default()
    };
    assert!(run(&host, &create(64)).is_err());
    assert_eq!(host.size(IMAGE), None);
    assert!(host.calls().contains(&format!("rm {IMAGE}")));
}

/// Decision 24: grow is online (the file, the loop device, then the filesystem); the same size
/// leaves the file as it is but finishes the device and the filesystem (a grow that stopped
/// after the file grew); a smaller one is refused.
#[test]
fn grow_is_online_and_never_shrinks() {
    let host = FakeHost::default();
    run(&host, &create(64)).unwrap();
    let _ = host.calls();

    let grown = run(&host, &grow(128)).unwrap();
    assert_eq!(grown.size_mib, 128);
    assert_eq!(
        host.calls(),
        [
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            format!("set_len {IMAGE} 128"),
            "losetup -c /dev/loop0".to_owned(),
            "resize2fs /dev/loop0".to_owned(),
        ]
    );
    assert_eq!(run(&host, &grow(128)).unwrap().size_mib, 128);
    assert_eq!(
        host.calls(),
        [
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            "losetup -c /dev/loop0".to_owned(),
            "resize2fs /dev/loop0".to_owned(),
        ]
    );

    let refused = run(&host, &grow(64)).unwrap_err();
    assert!(refused.contains("only grows"), "{refused}");
    assert_eq!(host.size(IMAGE), Some(128 * MIB));
}

/// Close unmounts then detaches, and is idempotent; delete closes and removes the data.
#[test]
fn close_detaches_and_delete_removes_the_data() {
    let host = FakeHost::default();
    run(&host, &create(64)).unwrap();
    let _ = host.calls();

    let closed = run(&host, &close()).unwrap();
    assert_eq!((closed.device, closed.size_mib), (None, 64));
    assert_eq!(
        host.calls(),
        [
            format!("losetup --noheadings --output NAME -j {IMAGE}"),
            format!("umount {AT}"),
            "losetup -d /dev/loop0".to_owned(),
        ]
    );
    run(&host, &close()).unwrap();
    assert_eq!(
        host.calls(),
        [format!("losetup --noheadings --output NAME -j {IMAGE}")],
        "nothing left to close"
    );

    run(&host, &create(64)).unwrap();
    let deleted = run(
        &host,
        &HelperOp::Delete {
            image: IMAGE.into(),
            mountpoint: AT.into(),
        },
    )
    .unwrap();
    assert_eq!(deleted, HelperAnswer::default());
    assert_eq!(host.size(IMAGE), None);
    assert!(host.loops.borrow().is_empty() && host.mounts.borrow().is_empty());
    assert!(!host.dirs.borrow().contains(AT));
}

/// What the helper refuses before it touches anything: paths it would misread, a file that is
/// not an image, a size of 0, and a mount point that holds something else.
#[test]
fn bad_paths_sizes_and_a_taken_mount_point_are_refused() {
    let host = FakeHost::default();
    for (image, at, why) in [
        ("relative.img", AT, "not an absolute path"),
        ("/srv/../etc/x.img", AT, "`..`"),
        ("/srv/a b.img", AT, "a space"),
        ("/srv/data", AT, "not an `.img` file"),
        (IMAGE, "/var/lib/ever-one/volumes/./x", "`.`"),
    ] {
        let op = HelperOp::Open {
            image: image.into(),
            mountpoint: at.into(),
        };
        let refused = run(&host, &op).unwrap_err();
        assert!(refused.contains(why), "{image} {at}: {refused}");
    }
    assert!(
        run(&host, &create(0))
            .unwrap_err()
            .contains("1 MiB or more")
    );
    assert!(host.calls().is_empty(), "nothing ran");

    host.mounts
        .borrow_mut()
        .insert(AT.into(), "/dev/sdb1".into());
    let refused = run(&host, &create(64)).unwrap_err();
    assert!(
        refused.contains("already has `/dev/sdb1` mounted"),
        "{refused}"
    );
}

/// The operations as the agent sends them, and the answer line it reads back.
#[test]
fn operations_and_answers_read_as_json() {
    let op: HelperOp = serde_json::from_str(
        r#"{ "op": "create", "image": "/p/ever-res_v.img", "mountpoint": "/m", "size_mib": 64 }"#,
    )
    .unwrap();
    assert_eq!(op.name(), "create");
    assert_eq!(
        serde_json::to_value(&op).unwrap().get("encrypted"),
        None,
        "unencrypted is the default, left out"
    );
    let encrypted: HelperOp = serde_json::from_str(
        r#"{ "op": "create", "image": "/p/ever-res_v.img", "mountpoint": "/m", "size_mib": 64, "encrypted": true }"#,
    )
    .unwrap();
    assert!(matches!(
        encrypted,
        HelperOp::Create {
            encrypted: true,
            ..
        }
    ));
    let both = Keys {
        current: Some("a".into()),
        next: Some("b".into()),
    };
    assert_eq!(Keys::from_line(&both.to_line()).unwrap(), both);
    assert!(Keys::from_line(r#"{"current":"a","x":1}"#).is_err());
    assert!(
        serde_json::from_str::<HelperOp>(
            r#"{ "op": "open", "image": "/a.img", "mountpoint": "/m", "x": 1 }"#
        )
        .is_err()
    );
    assert!(serde_json::from_str::<HelperOp>(r#"{ "op": "format", "image": "/a.img" }"#).is_err());
    let (line, code) = answer_line(&Ok(HelperAnswer {
        device: Some("/dev/loop3".into()),
        loop_device: None,
        mountpoint: Some("/m".into()),
        size_mib: 64,
        created: true,
        snapshot: None,
    }));
    assert_eq!(code, 0);
    let back: HelperAnswer = serde_json::from_str(&line).unwrap();
    assert_eq!(back.device.as_deref(), Some("/dev/loop3"));
    let (line, code) = answer_line(&Err("no".into()));
    assert_eq!((line.as_str(), code), (r#"{"error":"no"}"#, 1));
}

/// A-H13-1 for the `image` driver's privileged steps, on the real tools: create, write, close,
/// open again (the data is there), grow online (the filesystem is bigger), delete (the file is
/// gone). Runs only where it can: Linux, privileged, `EVER_ONE_HELPER_IT=1`.
#[test]
fn the_image_driver_on_a_real_host() {
    // Elsewhere it passes without running: set EVER_ONE_HELPER_IT=1 in a privileged Linux
    // container to run it.
    if std::env::var("EVER_ONE_HELPER_IT").as_deref() != Ok("1") {
        return;
    }
    let host = SystemHost::here();
    let dir = std::env::temp_dir().join(format!("ever-one-helper-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let image = dir.join("ever-res_it.img").to_string_lossy().into_owned();
    let at = dir.join("mnt").to_string_lossy().into_owned();
    let op = |op: &str, size_mib: u64| -> HelperOp {
        serde_json::from_value(serde_json::json!({
            "op": op, "image": image, "mountpoint": at, "size_mib": size_mib,
        }))
        .or_else(|_| {
            serde_json::from_value(serde_json::json!({
                "op": op, "image": image, "mountpoint": at,
            }))
        })
        .unwrap()
    };
    let size_of = |path: &str| -> u64 {
        host.run("df", &["-B1", "--output=size", path])
            .unwrap()
            .lines()
            .nth(1)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };

    let made = run(&host, &op("create", 64)).unwrap();
    assert!(made.created && made.device.is_some(), "{made:?}");
    // Sparse: the file is 64 MiB long and holds far less.
    let allocated = host.run("du", &["-B1", "--", &image]).unwrap();
    let allocated: u64 = allocated
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(allocated < 64 * MIB, "sparse: {allocated} bytes on disk");
    std::fs::write(format!("{at}/hello"), "kept").unwrap();
    let small = size_of(&at);

    run(&host, &op("close", 0)).unwrap();
    assert!(
        !std::path::Path::new(&format!("{at}/hello")).exists(),
        "unmounted"
    );
    let again = run(&host, &op("create", 64)).unwrap();
    assert!(!again.created, "opened, not formatted");
    assert_eq!(
        std::fs::read_to_string(format!("{at}/hello")).unwrap(),
        "kept"
    );

    let grown = run(&host, &op("grow", 128)).unwrap();
    assert_eq!(grown.size_mib, 128);
    assert!(
        size_of(&at) > small + 50 * MIB,
        "the filesystem grew online"
    );
    assert_eq!(
        std::fs::read_to_string(format!("{at}/hello")).unwrap(),
        "kept"
    );

    run(&host, &op("delete", 0)).unwrap();
    assert!(!std::path::Path::new(&image).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

fn restore_archive(into: &str, mounted: bool, id: &str) -> HelperOp {
    HelperOp::RestoreArchive {
        pool: POOL.into(),
        name: "ever-res_v".into(),
        into: into.into(),
        mounted,
        snapshot: id.into(),
    }
}

/// Decision 26 from an archive: the tree replaced by the archive's, a `dir`
/// volume's in its directory, an open `image` volume's under its mount with its current key;
/// a missing archive, a closed image, a wrong key or a bad path are refused.
#[test]
fn an_archive_restores_the_tree_it_holds() {
    let host = FakeHost::default();
    run(&host, &archive(DATA, false, "snap_a")).unwrap();
    let _ = host.calls();
    let restored = run(&host, &restore_archive(DATA, false, "snap_a")).unwrap();
    assert_eq!(restored.snapshot.as_deref(), Some(ARCHIVED));
    assert_eq!(host.calls(), [format!("unarchive {ARCHIVED} {DATA} plain")]);
    let missing = run(&host, &restore_archive(DATA, false, "snap_x")).unwrap_err();
    assert!(missing.contains("has no archive `snap_x`"), "{missing}");
    let outside = run(&host, &restore_archive("data", false, "snap_a")).unwrap_err();
    assert!(outside.contains("restored directory"), "{outside}");

    // An encrypted image's, open, with the key it was archived under.
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    run_with(&host, &archive(AT, true, "snap_b"), &key("k1")).unwrap();
    let archived_b = ARCHIVED.replace("snap_a", "snap_b");
    let _ = host.calls();
    run_with(&host, &restore_archive(AT, true, "snap_b"), &key("k1")).unwrap();
    assert_eq!(
        host.calls(),
        [format!("unarchive {archived_b} {AT} with k1")]
    );
    let wrong = run_with(&host, &restore_archive(AT, true, "snap_b"), &key("k2")).unwrap_err();
    assert!(wrong.contains("does not open it"), "{wrong}");
    run(&host, &close()).unwrap();
    let closed = run_with(&host, &restore_archive(AT, true, "snap_b"), &key("k1")).unwrap_err();
    assert!(
        closed.contains("is restored only while it is open"),
        "{closed}"
    );
}

fn wipe(into: &str, mounted: bool) -> HelperOp {
    HelperOp::Wipe {
        pool: POOL.into(),
        name: "ever-res_v".into(),
        into: into.into(),
        mounted,
    }
}

/// Decision 27's wipe: a `dir` volume's directory emptied, an open `image` volume's
/// filesystem under its mount; a closed image, a path outside the host's tree or a name that is
/// not a volume's are refused before anything is removed, and a failure says so.
#[test]
fn a_wipe_empties_the_volumes_tree() {
    let host = FakeHost::default();
    run(&host, &wipe(DATA, false)).unwrap();
    assert_eq!(host.calls(), [format!("wipe {DATA}")]);
    let outside = run(&host, &wipe("data", false)).unwrap_err();
    assert!(outside.contains("wiped directory"), "{outside}");
    let unnamed = run(
        &host,
        &HelperOp::Wipe {
            pool: POOL.into(),
            name: "web".into(),
            into: DATA.into(),
            mounted: false,
        },
    )
    .unwrap_err();
    assert!(unnamed.contains("not a volume's engine name"), "{unnamed}");
    assert!(host.calls().is_empty(), "nothing removed");

    // An image's, while it is open.
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    let _ = host.calls();
    run(&host, &wipe(AT, true)).unwrap();
    assert_eq!(host.calls(), [format!("wipe {AT}")]);
    run(&host, &close()).unwrap();
    let _ = host.calls();
    let closed = run(&host, &wipe(AT, true)).unwrap_err();
    assert!(
        closed.contains("is wiped only while it is open"),
        "{closed}"
    );
    assert!(host.calls().iter().all(|c| !c.starts_with("wipe ")));

    let failing = FakeHost {
        failing: Some("wipe"),
        ..FakeHost::default()
    };
    let failed = run(&failing, &wipe(DATA, false)).unwrap_err();
    assert!(failed.contains("could not be removed"), "{failed}");
}

/// Q-4d: a rotation writes the volume's encrypted archives again under the next key,
/// through a `.partial` file renamed over each; one from before an earlier rotation is left as it
/// is, and a rerun finds the others done.
#[test]
fn a_rotation_rekeys_the_images_archives_too() {
    let host = FakeHost::default();
    run_with(&host, &create_encrypted(64), &key("k1")).unwrap();
    run_with(&host, &archive(AT, true, "snap_b"), &key("k1")).unwrap();
    let archived_b = ARCHIVED.replace("snap_a", "snap_b");
    let old = ARCHIVED.replace("snap_a", "snap_old");
    host.files.borrow_mut().insert(old.clone(), MIB);
    host.luks
        .borrow_mut()
        .insert(old.clone(), BTreeSet::from(["k0".to_owned()]));
    let _ = host.calls();

    run_with(&host, &rekey(), &keys("k1", "k2")).unwrap();
    let slots = |path: &str| host.luks.borrow()[path].clone();
    assert_eq!(slots(&archived_b), BTreeSet::from(["k2".to_owned()]));
    assert_eq!(
        slots(&old),
        BTreeSet::from(["k0".to_owned()]),
        "left as it is"
    );
    let calls = host.calls();
    let partial = format!("{archived_b}.partial");
    assert!(
        calls.contains(&format!("rekey_archive {archived_b} {partial}"))
            && calls.contains(&format!("mv -f {partial} {archived_b}")),
        "{calls:?}"
    );
    assert!(host.size(&partial).is_none());

    run_with(&host, &rekey(), &keys("k1", "k2")).unwrap();
    assert!(
        !host.calls().iter().any(|c| c.starts_with("rekey_archive")),
        "a rerun finds it done"
    );
}

/// The real host freezes only a mount: a directory that is none is refused before `fsfreeze`
/// runs (freezing it would freeze the filesystem under it). A program that is not installed is
/// named as such, never an exit status (CI's `node-sandbox` engine host had no `fsfreeze`).
#[test]
fn the_system_host_freezes_only_a_mount_and_names_a_missing_program() {
    let host = SystemHost::here();
    let dir = std::env::temp_dir().join(format!("ever-one-freeze-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let refused = host.freeze(dir.to_str().unwrap(), true).unwrap_err();
    let _ = std::fs::remove_dir(&dir);
    assert!(refused.contains("nothing is mounted at"), "{refused}");
    let missing = host.run("ever-one-no-such-program", &[]).unwrap_err();
    assert!(
        missing
            .contains("`ever-one-no-such-program` is not installed where the volume helper runs"),
        "{missing}"
    );
}
