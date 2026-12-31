//! Single-name updates of an ignored development input file. Serialize
//! writers on the directory so replacing the file never releases the lock.
use super::{Command, check_text, private_file};
use crate::app_dev::{ignored, worker::Bundle};
use anyhow::{Context as _, Result, ensure};
use nix::{libc, unistd::Uid};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{IsTerminal as _, Read as _, Write};
use std::os::{
    fd::AsRawFd as _,
    unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
};
use std::path::Path;

const MESSAGE: &str = "initialize Git and ignore .ever/ before supplying local settings";

fn input() -> Result<String> {
    let source = std::io::stdin();
    ensure!(
        !source.is_terminal(),
        "redirect one value from a private file or pipe. Do not enter it at the terminal"
    );
    let mut value = String::new();
    source
        .lock()
        .take(8195)
        .read_to_string(&mut value)
        .context("expected one line of UTF-8 input")?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    check_text(&value)?;
    ensure!(!value.is_empty(), "use clear to remove an input");
    Ok(value)
}

fn update(old: &str, name: &str, value: Option<&str>) -> Result<String> {
    let mut text = String::new();
    let mut found = false;
    for line in old.split_inclusive('\n') {
        if line.split_once('=').is_some_and(|(key, _)| key == name) {
            ensure!(!found, "duplicate local input");
            found = true;
            if let Some(next) = value {
                text.push_str(name);
                text.push('=');
                text.push_str(next);
                if line.ends_with("\r\n") {
                    text.push_str("\r\n");
                } else if line.ends_with('\n') {
                    text.push('\n');
                }
            }
        } else {
            text.push_str(line);
        }
    }
    if !found && let Some(next) = value {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(name);
        text.push('=');
        text.push_str(next);
        text.push('\n');
    }
    ensure!(text.len() <= 65_536, "keep .ever/secrets.env within 64 KiB");
    Ok(text)
}

fn lock(root: &Path) -> Result<File> {
    ignored(root, ".ever/secrets.env", MESSAGE)?;
    let dir = root.join(".ever");
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(&dir)
        .context("use a regular .ever directory")?;
    let info = handle.metadata()?;
    ensure!(
        info.uid() == Uid::effective().as_raw() && info.mode() & 0o022 == 0,
        "protect the .ever directory from other writers"
    );
    handle
        .try_lock()
        .context("local inputs are busy. Try again")?;
    Ok(handle)
}

fn replace(root: &Path, dir: &File, old: Option<&str>, next: &str) -> Result<()> {
    let folder = format!("/proc/self/fd/{}", dir.as_raw_fd());
    let path = Path::new(&folder).join("secrets.env");
    if old.is_some() {
        ensure!(
            path.symlink_metadata()?.mode() & 0o7777 == 0o600,
            "make the input file owner-writable before changing it"
        );
    }
    let name = format!(".inputs-{}", ulid::Ulid::new());
    ignored(root, &format!(".ever/{name}"), MESSAGE)?;
    let temp = Path::new(&folder).join(&name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(next.as_bytes())?;
        file.sync_all()?;
        let current = root.join(".ever").symlink_metadata()?;
        let pinned = dir.metadata()?;
        ensure!(
            current.dev() == pinned.dev() && current.ino() == pinned.ino(),
            "project folder changed"
        );
        ignored(root, ".ever/secrets.env", MESSAGE)?;
        ensure!(
            private_file(root)?.as_deref() == old,
            "local settings changed. Try again"
        );
        std::fs::rename(&temp, &path)?;
        dir.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub(super) fn change(
    root: &Path,
    command: &Command,
    bundle: &Bundle,
    machine: bool,
    out: &mut impl Write,
) -> Result<()> {
    let (name, set) = match command {
        Command::Set { name, stdin: true } => (name, true),
        Command::Clear { name } => (name, false),
        _ => anyhow::bail!("supply one local setting using --stdin"),
    };
    let declaration = bundle
        .settings
        .0
        .get(name)
        .filter(|b| b.input)
        .context("choose a prompted setting from ever one dev settings list")?;
    let value = set.then(input).transpose()?;
    let dir = lock(root)?;
    let old = private_file(root)?;
    let current = crate::app_author::preview_worker(root)?.context("worker App changed")?;
    ensure!(current == *bundle, "worker or settings changed. Try again");
    let next = update(old.as_deref().unwrap_or_default(), name, value.as_deref())?;
    let changed = value != declaration.value;
    if changed {
        replace(root, &dir, old.as_deref(), &next)?;
    }
    if machine {
        let report = serde_json::json!({"name":name,"set":set,"changed":changed});
        writeln!(out, "{report}")?;
    } else {
        let state = if set { "set" } else { "missing" };
        writeln!(out, "{name}  {state}")?;
    }
    Ok(())
}
