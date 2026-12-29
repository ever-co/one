//! A folder can select one of the built-in people. Nothing in the checkout selects a person.
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use ever_one_app_gateway_core::PreviewPerson;
use sha2::{Digest as _, Sha256};

#[derive(Debug, Copy, Clone, clap::ValueEnum)]
pub(super) enum Name {
    Ana,
    Ben,
    Visitor,
}

impl Name {
    fn label(self) -> &'static str {
        match self {
            Self::Ana => "Ana",
            Self::Ben => "Ben",
            Self::Visitor => "Visitor",
        }
    }
}

pub(super) struct Selection {
    path: PathBuf,
}

impl Selection {
    pub(super) fn for_folder(root: &Path) -> Result<Self> {
        ensure!(
            std::env::var_os("EVER_APP_TOKEN").is_none()
                && std::env::var_os("EVER_SERVICES_URL").is_none()
                && std::env::var_os("EVER_ENVIRONMENT").is_none_or(|v| v == "local"),
            "use an isolated development environment without deployment credentials or a services URL"
        );
        let home = std::env::home_dir()
            .filter(|p| p.is_absolute())
            .context("cannot find the user home directory")?;
        let key = hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let path = home.join(".ever/dev/people").join(key);
        ensure!(
            !path.starts_with(root),
            "choose an App folder separate from the local profile"
        );
        Ok(Self { path })
    }

    pub(super) fn current(&self) -> PreviewPerson {
        self.read().unwrap_or_default()
    }

    fn read(&self) -> Option<PreviewPerson> {
        let metadata = self.path.symlink_metadata().ok()?;
        if !metadata.is_file() || metadata.len() > 7 {
            return None;
        }
        let mut bytes = vec![];
        std::fs::File::open(&self.path)
            .ok()?
            .take(8)
            .read_to_end(&mut bytes)
            .ok()?;
        match bytes.as_slice() {
            b"Ana" => Some(PreviewPerson::Ana),
            b"Ben" => Some(PreviewPerson::Ben),
            _ => None,
        }
    }

    pub(super) fn select(&self, name: Name, json: bool) -> Result<()> {
        let dir = self.path.parent().context("missing local profile")?;
        std::fs::create_dir_all(dir)?;
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "expected a local profile directory"
        );
        let temp = dir.join(format!(".next-{}", ulid::Ulid::new()));
        let mut writer = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        writer.write_all(name.label().as_bytes())?;
        writer.sync_all()?;
        drop(writer);
        std::fs::rename(temp, &self.path)?;
        let mut out = std::io::stdout().lock();
        if json {
            writeln!(
                out,
                "{}",
                serde_json::json!({"status":"selected","environment":"local","person":name.label()})
            )?;
        } else {
            writeln!(
                out,
                "Local worker preview as {}. Refresh after the next reload.",
                name.label()
            )?;
        }
        Ok(())
    }
}
