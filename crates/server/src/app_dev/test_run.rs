//! One immutable snapshot and a fresh gateway. A repository cannot choose
//! the test executable. Only the operator's arguments after -- can do so.
use anyhow::{Context as _, Result, ensure};
use serde_json::json;
use std::{ffi::OsString, io::Write as _, path::Path, process::Stdio, time::Duration};

#[derive(Debug, clap::Args)]
pub(super) struct TestRun {
    /// Start a worker as a named test person. Defaults to Visitor.
    #[arg(long = "as", value_name = "NAME")]
    pub(super) person: Option<String>,
    /// Trusted local test program and arguments. Omit to check GET /.
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<OsString>,
}

impl TestRun {
    pub(super) async fn run(&self, root: &Path, machine: bool) -> Result<i32> {
        let exit = if let Some(bundle) = crate::app_author::preview_worker(root)? {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            {
                super::worker::test(root, &bundle, self, machine).await?
            }
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            {
                drop(bundle);
                anyhow::bail!("local worker tests require Linux x86-64 or WSL with Bubblewrap")
            }
        } else {
            ensure!(self.person.is_none(), "test people require a worker App");
            let (running, url) = super::serve_package(super::load(root).await?).await?;
            let result = self.execute(root, &url, machine).await;
            running.drain().await;
            result?
        };
        let status = if exit == 0 { "passed" } else { "failed" };
        let mut out = std::io::stdout().lock();
        if machine {
            writeln!(
                out,
                "{}",
                json!({"status":status,"exitCode":exit,"ephemeral":true})
            )?;
        } else {
            writeln!(out, "App test {status} (exit {exit}).")?;
        }
        Ok(exit)
    }

    pub(super) async fn execute(&self, root: &Path, url: &str, machine: bool) -> Result<i32> {
        let Some((program, args)) = self.command.split_first() else {
            let origin = reqwest::Url::parse(url)?;
            let host = origin.host_str().context("missing local App host")?;
            let port = origin.port().context("missing local App port")?;
            let response = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .resolve(host, (std::net::Ipv4Addr::LOCALHOST, port).into())
                .timeout(Duration::from_secs(10))
                .build()?
                .get(origin)
                .send()
                .await
                .context("could not check the local App")?;
            return Ok(i32::from(!response.status().is_success()));
        };
        let mut child = tokio::process::Command::new(program);
        child
            .args(args)
            .current_dir(root)
            .env_clear()
            .stdin(Stdio::null())
            .kill_on_drop(true);
        for var in [
            "PATH",
            "SystemRoot",
            "TEMP",
            "TMP",
            "TMPDIR",
            "LANG",
            "LC_ALL",
        ] {
            if let Some(value) = std::env::var_os(var) {
                child.env(var, value);
            }
        }
        child
            .env("EVER_APP_URL", url)
            .env("EVER_ENVIRONMENT", "local");
        if machine {
            child.stdout(Stdio::null());
        }
        let mut job = child.spawn().context("start the test command after --")?;
        tokio::select! {
            result=job.wait()=>Ok(result?.code().unwrap_or(1)),
            stopped=tokio::signal::ctrl_c()=>{
                stopped?;
                job.kill().await?;
                Ok(130)
            }
        }
    }
}
