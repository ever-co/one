//! Runtime text bindings for an explicitly started development worker.
//! The private map is never formatted, serialized or passed to a child as its environment.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod local;

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context as _, Result, ensure};
use serde_json::Value;

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Command {
    /// List declarations and which inputs are missing, with no values.
    List,
    /// Set a prompted runtime value from one line of redirected standard input.
    Set {
        name: String,
        #[arg(long, required = true)]
        stdin: bool,
    },
    /// Remove one local input. A required input pauses the running preview.
    Clear { name: String },
}

impl Command {
    pub(in crate::app_dev) fn run(&self, root: &Path, machine: bool) -> Result<()> {
        use std::io::Write as _;
        let bundle = crate::app_author::preview_worker(root)?
            .context("local settings require a worker App")?;
        let mut out = std::io::stdout().lock();
        if matches!(self, Self::List) {
            let entries:Vec<_>=bundle.settings.0.iter().map(|(name,b)|{
                serde_json::json!({"name":name,"input":b.input,"required":b.required,"set":b.value.is_some()})
            }).collect();
            if machine {
                let report = serde_json::json!({"settings":entries,"next":bundle.next_setting()});
                writeln!(out, "{report}")?;
            } else {
                if entries.is_empty() {
                    writeln!(out, "No runtime settings declared.")?;
                }
                for (name, b) in &bundle.settings.0 {
                    let source = if !b.input {
                        "fixed"
                    } else if b.required {
                        "required"
                    } else {
                        "optional"
                    };
                    let state = if b.value.is_some() { "set" } else { "missing" };
                    writeln!(out, "{name}  {source}  {state}")?;
                }
                if let Some(next) = bundle.next_setting() {
                    writeln!(out, "Next  {next}")?;
                }
            }
            return Ok(());
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return local::change(root, self, &bundle, machine, &mut out);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        anyhow::bail!("local worker settings require Linux x86-64 or WSL")
    }
}

#[derive(Default, Eq, PartialEq)]
pub(super) struct Settings(BTreeMap<String, Binding>);

#[derive(Eq, PartialEq)]
struct Binding {
    input: bool,
    required: bool,
    value: Option<String>,
}

impl Settings {
    pub(super) fn read(
        root: &Path,
        spec: &mut Value,
        needs: &[super::needs::Need],
    ) -> Result<Self> {
        let Some(env) = spec
            .as_object_mut()
            .context("missing App spec")?
            .remove("env")
        else {
            return Ok(Self::default());
        };
        let entries = env.as_array().context("invalid settings")?;
        ensure!(entries.len() <= 64, "at most 64 local settings");
        let mut settings = Self::default();
        for entry in entries {
            let name = entry["name"].as_str().context("missing setting name")?;
            ensure!(
                name.len() <= 128
                    && name.starts_with(|c: char| c.is_ascii_uppercase())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    && !matches!(
                        name,
                        "EVER"
                            | "EVER_ENVIRONMENT"
                            | "EVER_APP_URL"
                            | "EVER_APP_ID"
                            | "EVER_GATEWAY_URL"
                            | "ASSETS"
                    )
                    && !needs.iter().any(|need| need.binding == name),
                "invalid or reserved local setting"
            );
            ensure!(
                settings
                    .0
                    .insert(name.to_owned(), Binding::declaration(entry)?)
                    .is_none(),
                "duplicate local setting"
            );
        }
        if settings.0.values().any(|b| b.input)
            && let Some(text) = private_file(root)?
        {
            settings.fill(&text)?;
        }
        Ok(settings)
    }

    fn fill(&mut self, text: &str) -> Result<()> {
        for line in text.lines() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let (name, value) = line
                .split_once('=')
                .context("use NAME=value in .ever/secrets.env")?;
            let binding = self
                .0
                .get_mut(name)
                .filter(|b| b.input && b.value.is_none())
                .context("unknown, fixed or repeated setting in .ever/secrets.env")?;
            check_text(value)?;
            ensure!(!value.is_empty(), "omit empty entries in .ever/secrets.env");
            binding.value = Some(value.to_owned());
        }
        Ok(())
    }

    pub(super) fn next(&self) -> Option<String> {
        self.0
            .iter()
            .find(|(_, b)| b.input && b.required && b.value.is_none())
            .map(|(name, _)| format!("ever one dev settings set {name} --stdin"))
    }

    pub(super) fn complete(&self) -> bool {
        self.0.values().all(|b| !b.required || b.value.is_some())
    }

    pub(super) fn report(&self) -> BTreeMap<&str, &'static str> {
        self.0
            .iter()
            .map(|(name, b)| {
                (
                    name.as_str(),
                    if b.value.is_some() { "set" } else { "missing" },
                )
            })
            .collect()
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn same_inputs(&self, other: &Self) -> bool {
        self.0
            .iter()
            .filter(|(_, b)| b.input)
            .map(|(name, _)| name)
            .eq(other
                .0
                .iter()
                .filter(|(_, b)| b.input)
                .map(|(name, _)| name))
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn bindings(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        for (name, binding) in &self.0 {
            if let Some(value) = &binding.value {
                let _ = write!(
                    out,
                    ",(name={},text={})",
                    super::literal(name),
                    super::literal(value)
                );
            }
        }
        out
    }
}

fn check_text(value: &str) -> Result<()> {
    ensure!(
        value.len() <= 8192 && !value.chars().any(char::is_control),
        "use a single line of text up to 8192 bytes per setting"
    );
    Ok(())
}

impl Binding {
    fn declaration(entry: &Value) -> Result<Self> {
        ensure!(
            entry.as_object().is_some_and(|o| o.keys().all(|k| matches!(
                k.as_str(),
                "name" | "value" | "description" | "secret" | "phase" | "prompt"
            ))) && entry.get("phase").is_none_or(|phase| phase == "runtime"),
            "local workers support runtime text and prompted secrets only"
        );
        let input = ever_one_app_document::is_secret_setting(entry);
        let value = entry.get("value").and_then(Value::as_str);
        let prompt = entry.get("prompt");
        ensure!(
            prompt.is_none_or(|p| p.get("group").is_none()),
            "grouped features require a settings plan"
        );
        ensure!(
            input == prompt.is_some() && input != value.is_some(),
            "use a fixed text value or a secret prompt"
        );
        if let Some(text) = value {
            check_text(text)?;
        }
        Ok(Self {
            input,
            required: prompt.is_none_or(|p| p.get("required") != Some(&Value::Bool(false))),
            value: value.map(str::to_owned),
        })
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn private_file(root: &Path) -> Result<Option<String>> {
    use nix::{libc, unistd::Uid};
    use std::{
        fs::OpenOptions,
        io::Read as _,
        os::{
            fd::AsRawFd as _,
            unix::fs::{MetadataExt as _, OpenOptionsExt as _},
        },
    };
    const LIMIT: u64 = 65_536;
    let path = root.join(".ever/secrets.env");
    if !super::super::settings_file(root)? {
        return Ok(None);
    }
    let uid = Uid::effective().as_raw();
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(root.join(".ever"))
        .context("use a regular .ever directory")?;
    let info = dir.metadata()?;
    ensure!(
        info.uid() == uid && info.mode() & 0o022 == 0,
        "protect the .ever directory from other writers"
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}/secrets.env", dir.as_raw_fd()))
        .context("use a regular .ever/secrets.env file")?;
    let info = file.metadata()?;
    ensure!(
        info.is_file()
            && info.nlink() == 1
            && info.uid() == uid
            && matches!(info.mode() & 0o7777, 0o400 | 0o600),
        "use a private file you own and run chmod 600 .ever/secrets.env"
    );
    ensure!(info.len() <= LIMIT, "keep .ever/secrets.env within 64 KiB");
    super::super::check_secrets(root)?;
    let now = path.symlink_metadata()?;
    ensure!(
        info.ino() == now.ino() && info.dev() == now.dev(),
        "local settings changed while checking"
    );
    let mut text = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut text)
        .context("use UTF-8 for .ever/secrets.env")?;
    ensure!(
        text.len() as u64 == info.len(),
        "local settings changed while reading"
    );
    Ok(Some(text))
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn private_file(_: &Path) -> Result<Option<String>> {
    anyhow::bail!("local worker settings require Linux x86-64 or WSL")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_runtime_sources() {
        for entry in [
            json!({"value":"plain","phase":"build"}),
            json!({"secret":true,"value":"plain"}),
            json!({"generate":{"type":"random"}}),
            json!({"from":"${app.url}"}),
            json!({"prompt":{"description":"test"}}),
            json!({"secret":true,"prompt":{},"validate":{}}),
            json!({"value":"line\nbreak"}),
        ] {
            assert!(Binding::declaration(&entry).is_err());
        }
    }

    #[test]
    fn prompted_values_stay_literal_and_out_of_status() -> Result<()> {
        let prompt =
            |required| Binding::declaration(&json!({"secret":true,"prompt":{"required":required}}));
        let mut settings = Settings(BTreeMap::from([
            ("OPTIONAL".into(), prompt(false)?),
            ("SECRET".into(), prompt(true)?),
            (
                "LABEL".into(),
                Binding::declaration(&json!({"value":"label"}))?,
            ),
        ]));
        assert!(!settings.complete());
        settings.fill("# sample\nSECRET= $HOME=a # b \r\n")?;
        assert!(settings.complete());
        assert_eq!(settings.0["SECRET"].value.as_deref(), Some(" $HOME=a # b "));
        assert_eq!(
            settings.report(),
            BTreeMap::from([("LABEL", "set"), ("OPTIONAL", "missing"), ("SECRET", "set")])
        );
        for invalid in ["SECRET=again", "LABEL=override", "OPTIONAL=", "EXTRA=value"] {
            assert!(settings.fill(invalid).is_err());
        }
        Ok(())
    }
}
