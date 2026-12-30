//! Selection is private to the operator, this folder and its signed test policy.
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use ever_one_app_gateway_core::PreviewPerson;
use sha2::{Digest as _, Sha256};

pub(super) struct Selection {
    path: PathBuf,
    pub(super) roster: super::roster::Roster,
}

impl Selection {
    pub(super) fn for_folder(root: &Path, roles: &[String]) -> Result<Self> {
        ensure!(
            std::env::var_os("EVER_APP_TOKEN").is_none()
                && std::env::var_os("EVER_SERVICES_URL").is_none()
                && std::env::var_os("EVER_ENVIRONMENT").is_none_or(|v| v == "local"),
            "use an isolated development environment without deployment credentials or a services URL"
        );
        let home = std::env::home_dir()
            .filter(|p| p.is_absolute())
            .context("cannot find the user home directory")?;
        let roster = super::roster::Roster::load(root, roles)?;
        let mut digest = Sha256::new();
        digest.update(root.as_os_str().as_encoded_bytes());
        digest.update([0]);
        digest.update(serde_json::to_vec(&roster.policy)?);
        let key = hex::encode(digest.finalize());
        let path = home.join(".ever/dev/people").join(key);
        ensure!(
            !path.starts_with(root),
            "choose an App folder separate from the local profile"
        );
        Ok(Self { path, roster })
    }

    pub(super) fn matches(&self, root: &Path, roles: &[String]) -> bool {
        super::roster::Roster::load(root, roles).is_ok_and(|new| new == self.roster)
    }

    pub(super) fn list(&self, json: bool) -> Result<()> {
        let names: Vec<_> = self.roster.people.keys().collect();
        let mut out = std::io::stdout().lock();
        if json {
            writeln!(
                out,
                "{}",
                serde_json::json!({"environment":"local","people":names})
            )?;
        } else {
            for name in names {
                writeln!(out, "{name}")?;
            }
        }
        Ok(())
    }

    pub(super) fn current(&self) -> PreviewPerson {
        self.read().unwrap_or_default()
    }

    fn read(&self) -> Option<PreviewPerson> {
        let metadata = self.path.symlink_metadata().ok()?;
        if !metadata.is_file() || metadata.len() > 48 {
            return None;
        }
        let mut bytes = vec![];
        std::fs::File::open(&self.path)
            .ok()?
            .take(49)
            .read_to_end(&mut bytes)
            .ok()?;
        self.roster
            .people
            .get(std::str::from_utf8(&bytes).ok()?)
            .cloned()
    }

    fn canonical(&self, name: &str) -> Result<&str> {
        self.roster
            .people
            .keys()
            .find(|label| label.eq_ignore_ascii_case(name))
            .map(String::as_str)
            .context("unknown test person, see dev people")
    }

    fn choose(&self, name: &str) -> Result<&str> {
        let name = self.canonical(name)?;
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
        writer.write_all(name.as_bytes())?;
        writer.sync_all()?;
        drop(writer);
        std::fs::rename(temp, &self.path)?;
        Ok(name)
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn answer(
        &self,
        request: ever_one_app_gateway_server::serve::SelectionRequest,
        root: &Path,
        roles: &[String],
        app: &str,
        writer: &tokio::sync::watch::Sender<PreviewPerson>,
    ) {
        if request.canceled() || !self.matches(root, roles) {
            return;
        }
        if let Some(person) = request.name()
            && self.choose(person).is_err()
        {
            return;
        }
        let person = self.current();
        let Some((name, _)) = self
            .roster
            .people
            .iter()
            .find(|(_, value)| **value == person)
        else {
            return;
        };
        writer.send_replace(person);
        request.answer(
            app,
            &self
                .roster
                .people
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            name,
        );
    }

    pub(super) async fn select(
        &self,
        root: &Path,
        app: &str,
        name: &str,
        json: bool,
    ) -> Result<()> {
        let name = self.canonical(name)?;
        #[cfg(unix)]
        let live = if let Some(_idle) = super::owner::idle(root)? {
            // Hold the same lock as startup until the saved selection is durable.
            self.choose(name)?;
            false
        } else {
            // A live process is authoritative. Never fall back to a delayed local
            // write when proof fails or the current test grant has changed.
            let (port, report) = super::owner::running(root, app, "worker").await?;
            super::open::select(&report, port, name).await?;
            true
        };
        #[cfg(not(unix))]
        let live = {
            let _ = (root, app);
            self.choose(name)?;
            false
        };
        let mut out = std::io::stdout().lock();
        if json {
            writeln!(
                out,
                "{}",
                serde_json::json!({"status":"selected","environment":"local","person":name,"live":live})
            )?;
        } else if live {
            writeln!(out, "Local worker preview as {name}. Refresh the page.")?;
        } else {
            writeln!(out, "Selected {name} for the next local worker preview.")?;
        }
        Ok(())
    }
}
