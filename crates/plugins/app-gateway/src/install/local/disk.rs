//! Private node state. No path, command or digest comes from a claim or
//! control-plane RPC. Serialize setup on the state directory's own inode.
use super::{Config, GatewayWish, HostStep, Result, io, refused, unavailable};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

const WANTED: &str = "wanted.json";
const SEAL: &str = "sealing.key";
pub(super) const STORE: &str = "gateway.sqlite";

pub(super) struct Prepared {
    pub lock: File,
    pub gateway: File,
    pub caddy: File,
    pub folder: PathBuf,
    pub key: Zeroizing<Vec<u8>>,
    pub generation: u64,
}

fn private(path: &Path) -> Result<fs::Metadata> {
    let info = fs::symlink_metadata(path).map_err(io)?;
    if !path.is_absolute()
        || path.canonicalize().map_err(io)? != path
        || info.uid() != nix::unistd::geteuid().as_raw()
    {
        return Err(refused());
    }
    Ok(info)
}

fn folder(path: &Path) -> Result<()> {
    let dir = private(path)?;
    if !dir.is_dir() || dir.mode() & 0o7777 != 0o700 {
        return Err(refused());
    }
    Ok(())
}

fn socket_path(path: &Path) -> bool {
    path.as_os_str().len() < 108
        && path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_'))
}

pub(super) fn socket(path: &Path) -> Result<()> {
    if !socket_path(path) {
        return Err(refused());
    }
    folder(path.parent().ok_or_else(refused)?)?;
    let info = private(path)?;
    if !info.file_type().is_socket() || info.mode() & 0o007 != 0 {
        return Err(refused());
    }
    Ok(())
}

pub(super) fn dependencies(c: &Config) -> Result<()> {
    folder(&c.state)?;
    if !socket_path(&c.state.join("run-0000000000000000/gateway.sock")) {
        return Err(refused());
    }
    socket(&c.link)?;
    if let Some(app) = &c.app {
        socket(&app.path)?;
        let upstream = fs::metadata(&app.path).map_err(io)?;
        let link = fs::metadata(&c.link).map_err(io)?;
        if upstream.ino() == link.ino() && upstream.dev() == link.dev() {
            return Err(refused());
        }
    }
    Ok(())
}

// Keep the verified file open through exec. Launching via /proc/self/fd
// avoids a path-replacement window between validation and execution.
fn binary(path: &Path, expected: &str) -> Result<File> {
    if !path.is_absolute() || path.canonicalize().map_err(io)? != path {
        return Err(refused());
    }
    let mut file = File::open(path).map_err(io)?;
    let info = file.metadata().map_err(io)?;
    if !info.is_file()
        || info.mode() & 0o6022 != 0
        || info.mode() & 0o111 == 0
        || !(info.uid() == 0 || info.uid() == nix::unistd::geteuid().as_raw())
        || info.len() > 512 * 1024 * 1024
    {
        return Err(refused());
    }
    let mut hash = Sha256::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut chunk).map_err(io)?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    if format!("sha256:{}", hex::encode(hash.finalize())) != expected {
        return Err(refused());
    }
    Ok(file)
}

pub(super) fn persist(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().ok_or_else(refused)?;
    let temp = parent.join(format!(".setup-{}", ulid::Ulid::new()));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .map_err(io)?;
    file.write_all(bytes).map_err(io)?;
    file.sync_all().map_err(io)?;
    if path.try_exists().map_err(io)? {
        return Err(refused());
    }
    fs::rename(&temp, path).map_err(io)?;
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(io)
}

fn read(path: &Path, mode: u32) -> Result<Vec<u8>> {
    let info = private(path)?;
    if !info.is_file() || info.nlink() != 1 || info.mode() & 0o7777 != mode || info.len() > 16384 {
        return Err(refused());
    }
    fs::read(path).map_err(io)
}

pub(super) fn wanted(config: &Config) -> Result<GatewayWish> {
    folder(&config.state)?;
    let data = read(&config.state.join(WANTED), 0o600)?;
    let saved: Value = serde_json::from_slice(&data).map_err(|_| refused())?;
    if saved["owner"] != config.owner || saved["audience"] != config.audience {
        return Err(refused());
    }
    let wish = serde_json::from_value(saved["wish"].clone()).map_err(|_| refused())?;
    config.accepts(&wish)?;
    Ok(wish)
}

fn paths(c: &Config, wish: &GatewayWish) -> Result<bool> {
    dependencies(c)?;
    let exists = c.state.join(WANTED).try_exists().map_err(io)?;
    let store = c.state.join(STORE);
    if store.try_exists().map_err(io)? {
        let info = private(&store)?;
        if !exists || !info.is_file() || info.nlink() != 1 || info.mode() & 0o077 != 0 {
            return Err(refused());
        }
    }
    if exists && wanted(c)? != *wish {
        return Err(refused());
    }
    Ok(exists)
}

pub(super) fn plan(c: &Config, wish: &GatewayWish) -> Result<bool> {
    let exists = paths(c, wish)?;
    binary(&c.program, &c.digest)?;
    binary(&c.caddy, &c.caddy_digest)?;
    Ok(exists)
}

fn make_key(path: &Path) -> Result<()> {
    let random = Zeroizing::new(ever_one_crypto::random_key().map_err(|_| unavailable())?);
    let bytes = Zeroizing::new(
        STANDARD
            .decode(random.as_bytes())
            .map_err(|_| unavailable())?,
    );
    let key = Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.get(..32).ok_or_else(unavailable)?));
    let line = Zeroizing::new(format!("k1 {}\n", key.as_str()));
    persist(path, line.as_bytes(), 0o400)
}

pub(super) fn prepare(c: &Config, wish: &GatewayWish, step: HostStep) -> Result<Option<Prepared>> {
    folder(&c.state)?;
    let lock = File::open(&c.state).map_err(io)?;
    lock.try_lock().map_err(|_| refused())?;
    let exists = paths(c, wish)?;
    let seal = c.state.join(SEAL);
    if step == HostStep::Resources {
        if !exists {
            if !seal.try_exists().map_err(io)? {
                make_key(&seal)?;
            }
            let saved = json!({"owner":c.owner,"audience":c.audience,"wish":wish});
            persist(&c.state.join(WANTED), saved.to_string().as_bytes(), 0o600)?;
        }
        let _key = Zeroizing::new(read(&seal, 0o400)?);
        return Ok(None);
    }
    if !exists || step != HostStep::Start {
        return Err(refused());
    }
    let mut key = Zeroizing::new(read(&seal, 0o400)?);
    if key
        .strip_suffix(b"\n")
        .is_none_or(|line| line.contains(&b'\n'))
    {
        return Err(refused());
    }
    key.push(b'\n');
    let gateway = binary(&c.program, &c.digest)?;
    let caddy = binary(&c.caddy, &c.caddy_digest)?;
    let random = ulid::Ulid::new().0 & u128::from(u64::MAX);
    let generation = u64::try_from(random).map_err(|_| unavailable())?.max(1);
    let run = c.state.join(format!("run-{generation:016x}"));
    fs::DirBuilder::new().mode(0o700).create(&run).map_err(io)?;
    let pin = json!({"key":wish.policy_key,"owner":c.owner});
    persist(&run.join("pin.json"), pin.to_string().as_bytes(), 0o600)?;
    Ok(Some(Prepared {
        lock,
        gateway,
        caddy,
        folder: run,
        key,
        generation,
    }))
}
