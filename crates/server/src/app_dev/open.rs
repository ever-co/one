//! Open the verified App origin only. Never hand a browser the worker
//! switcher's private URL, a checkout-supplied argument or a shell command.
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::{owner, roster::Roster};

fn address(report: &Value, port: u16) -> Result<&str> {
    let url = report["url"].as_str().context("missing preview address")?;
    let nonce = url
        .strip_prefix("http://app-")
        .and_then(|s| s.strip_suffix(&format!(".localhost:{port}/")))
        .context("invalid preview address")?;
    ensure!(
        nonce.len() == 40
            && nonce
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "invalid preview address"
    );
    Ok(url)
}

pub(super) async fn run(root: &Path, person: Option<&str>, json: bool) -> Result<()> {
    let (name, form, selected) = if let Some(worker) = crate::app_author::preview_worker(root)? {
        let selected = person
            .map(|who| {
                Roster::load(root, &worker.roles)?
                    .people
                    .into_keys()
                    .find(|candidate| candidate.eq_ignore_ascii_case(who))
                    .context("unknown test person, see dev people")
            })
            .transpose()?;
        (worker.name, "worker", selected)
    } else {
        ensure!(person.is_none(), "test people require a worker App");
        (super::load(root).await?.name, "static", None)
    };
    let (port, report) = owner::running(root, &name, form).await?;
    let url = address(&report, port)?;
    if let Some(who) = &selected {
        select(&report, port, who).await?;
    }
    let mut output = json!({"status":"serving","url":url,"name":name,"form":form});
    if let Some(person) = selected {
        output["person"] = json!(person);
    }
    if json {
        return crate::app_release::output(true, &output);
    }
    writeln!(std::io::stdout().lock(), "{name}  {url}")?;
    tokio::task::spawn_blocking({
        let url = url.to_owned();
        move || launch(&url)
    })
    .await
    .context("browser launcher stopped")?
}

// The live switcher checks the current roster, commits the selection and
// updates the watch channel before acknowledging this request.
pub(super) async fn select(report: &Value, port: u16, who: &str) -> Result<()> {
    let host = format!("apps.localhost:{port}");
    let key = report["peopleUrl"]
        .as_str()
        .and_then(|s| s.strip_prefix(&format!("http://{host}/.ever/local#")))
        .filter(|s| {
            s.len() == 43
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        .context("invalid local switcher address")?;
    let mut response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?
        .post(format!("http://127.0.0.1:{port}/.ever/local"))
        .header("Host", &host)
        .header("Origin", format!("http://{host}"))
        .header("Sec-Fetch-Site", "same-origin")
        .header("X-Ever-Preview", key)
        .header("X-Ever-Person", who)
        .send()
        .await
        .context("test person selection failed")?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "the running preview refused this test person"
    );
    let mut body = Vec::new();
    while let Some(bytes) = response.chunk().await? {
        ensure!(body.len() + bytes.len() <= 8192, "invalid switcher reply");
        body.extend_from_slice(&bytes);
    }
    let chosen: Value = serde_json::from_slice(&body).context("invalid switcher reply")?;
    ensure!(
        chosen["current"] == who,
        "the running preview did not confirm this person"
    );
    Ok(())
}

fn launch(url: &str) -> Result<()> {
    let fallback = "open the printed address in your browser";
    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if Path::new("/usr/bin/wslview").is_file() {
        "/usr/bin/wslview"
    } else {
        "/usr/bin/xdg-open"
    };
    if !Path::new(program).is_file() {
        writeln!(
            std::io::stderr().lock(),
            "No desktop launcher found, {fallback}."
        )?;
        return Ok(());
    }
    let result = Command::new(program)
        .arg(url)
        .current_dir("/")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env_remove("BROWSER")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context(fallback)?;
    ensure!(result.success(), "{fallback}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_generated_app_origin_on_the_proved_port_can_open() {
        let host = format!("app-{}.localhost", "a".repeat(40));
        let url = format!("http://{host}:36000/");
        assert_eq!(address(&json!({"url":url}), 36000).unwrap(), url);
        for bad in [
            format!("{url}#secret"),
            format!("http://{host}:36001/"),
            format!("http://{host}@other.invalid:36000/"),
            format!("http://{host}.other.invalid:36000/"),
            format!("http://{host}:36000/;other"),
            "http://apps.localhost:36000/.ever/local".into(),
            "file:///tmp/test".into(),
        ] {
            assert!(address(&json!({"url":bad}), 36000).is_err());
        }
    }
}
