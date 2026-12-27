//! Task mode: run a command to completion in the checkout (a render build, `0 plugins …`),
//! stream its output to the platform as build logs, upload an artifact directory, push back the
//! declared paths as the person, and report the result.
//!
//! Callbacks (all `POST`, bearer = the job token):
//! - `<callback>/log` — `{"lines": [{"stream": "stdout"|"stderr", "text": …}]}`, batched;
//! - `<callback>/artifact` — the artifact directory as `application/gzip` (a tar.gz);
//! - `<callback>/result` — `{"ok", "exit_code", "output_tail", "json"}`, where `json` is the last
//!   line of stdout that parses as JSON (how `0 … --json` reports).

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{AgentConfig, AgentError, checkout, io, minimal_env, push_back};

/// The most output kept for the result's tail.
const TAIL_BYTES: usize = 64 * 1024;
/// The largest artifact uploaded.
const MAX_ARTIFACT: usize = 256 * 1024 * 1024;
/// Lines per log batch.
const BATCH: usize = 200;

struct Line {
    stream: &'static str,
    text: String,
}

/// The install the checkout's lockfile calls for, with install scripts off: what follows reads
/// the plugins' manifests, it runs none of their code. `None` without a `package.json`.
fn install_command(
    dir: &Path,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<Vec<String>> {
    let has = |f: &str| dir.join(f).exists();
    // Yarn 2+ (Berry) has no `--ignore-scripts`: `--mode=skip-build` skips the build scripts.
    let berry = has(".yarnrc.yml")
        || std::fs::read_to_string(dir.join("package.json")).is_ok_and(|p| {
            p.contains("\"packageManager\"") && p.contains("yarn@") && !p.contains("yarn@1.")
        });
    let args: (&str, &[&str]) = if has("pnpm-lock.yaml") {
        (
            "pnpm",
            &["install", "--frozen-lockfile", "--ignore-scripts"],
        )
    } else if has("yarn.lock") && berry {
        ("yarn", &["install", "--immutable", "--mode=skip-build"])
    } else if has("yarn.lock") {
        (
            "yarn",
            &["install", "--frozen-lockfile", "--ignore-scripts"],
        )
    } else if has("package-lock.json") {
        (
            "npm",
            &["ci", "--ignore-scripts", "--no-audit", "--no-fund"],
        )
    } else if has("bun.lock") || has("bun.lockb") {
        ("bun", &["install", "--frozen-lockfile", "--ignore-scripts"])
    } else if has("package.json") {
        (
            "npm",
            &[
                "install",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
                "--no-package-lock",
            ],
        )
    } else {
        return None;
    };
    Some(
        std::iter::once(program_path(args.0, env))
            .chain(args.1.iter().map(|a| (*a).to_owned()))
            .collect(),
    )
}

/// The program to start for `name`. On Windows a package manager may be an `.exe` or a `.cmd`
/// shim, and only an `.exe` is found by its bare name, so `PATH` is searched with `PATHEXT`.
fn program_path(name: &str, env: &std::collections::BTreeMap<String, String>) -> String {
    if !cfg!(windows) {
        return name.to_owned();
    }
    let get = |k: &str| {
        env.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var(k).ok())
    };
    let exts = get("PATHEXT").unwrap_or_else(|| ".EXE;.CMD;.BAT".into());
    for dir in std::env::split_paths(&get("PATH").unwrap_or_default()) {
        for ext in exts.split(';').filter(|e| !e.is_empty()) {
            let candidate = dir.join(format!("{name}{}", ext.to_ascii_lowercase()));
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    name.to_owned()
}

/// A log line, cut so that a batch stays well under the callback's body limit.
fn clip(line: &str) -> String {
    const MAX: usize = 2000;
    if line.len() <= MAX {
        return line.to_owned();
    }
    let mut end = MAX;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

/// The framework's `{ok, exitCode, output}` answer, marked as failed with `error` and `hint` (a
/// failure of the runner's own: the install, or the push), so the platform shows why.
fn failed_answer(answer: Option<Value>, error: &str, hint: &str) -> Value {
    let mut output = match answer {
        Some(Value::Object(mut envelope)) if envelope.contains_key("output") => envelope
            .remove("output")
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Some(other @ Value::Object(_)) => other,
        _ => json!({}),
    };
    output["error"] = json!(error);
    output["hint"] = json!(hint);
    json!({ "ok": false, "exitCode": 1, "output": output })
}

/// Installs the project's dependencies (when it has any), sending the output as build logs.
/// Returns why it failed.
async fn install(
    http: &reqwest::Client,
    cfg: &AgentConfig,
    workdir: &Path,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let Some(argv) = install_command(workdir, &cfg.program_env) else {
        return Ok(());
    };
    let started = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(workdir)
        .env_clear()
        .envs(minimal_env(&cfg.program_env))
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::select! {
        out = started => out.map_err(|e| format!("could not start `{}`: {e}", argv[0]))?,
        () = cancel.cancelled() => return Err("cancelled while installing dependencies".into()),
    };
    let mut lines = vec![json!({ "stream": "stdout", "text": format!("$ {}", argv.join(" ")) })];
    for (stream, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        let text = String::from_utf8_lossy(bytes);
        let all: Vec<&str> = text.lines().collect();
        let from = all.len().saturating_sub(BATCH);
        lines.extend(
            all[from..]
                .iter()
                .map(|l| json!({ "stream": stream, "text": clip(l) })),
        );
    }
    let _ = post_json(http, cfg, "log", &json!({ "lines": lines })).await;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "installing the project's dependencies failed (`{}` exited {})",
            argv.join(" "),
            output.status.code().unwrap_or(1)
        ))
    }
}

fn client() -> Result<reqwest::Client, AgentError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(io)
}

async fn post_json(
    http: &reqwest::Client,
    cfg: &AgentConfig,
    path: &str,
    body: &Value,
) -> Result<(), AgentError> {
    let Some(base) = cfg.callback.as_deref() else {
        return Ok(());
    };
    // Retried briefly: a deploy or a restart of the platform must not lose a build's result.
    let mut wait = Duration::from_millis(250);
    for attempt in 0..6 {
        let sent = http
            .post(format!("{}/{path}", base.trim_end_matches('/')))
            .bearer_auth(&cfg.token)
            .json(body)
            .send()
            .await;
        match sent {
            Ok(r) if r.status().is_success() => return Ok(()),
            Ok(r) if r.status().is_client_error() => {
                return Err(AgentError::Io(format!("{path}: {}", r.status())));
            }
            _ if attempt == 5 => break,
            _ => {
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
        }
    }
    Err(AgentError::Io(format!(
        "{path}: the platform did not answer"
    )))
}

/// Packs `dir` (relative paths) into a gzip-compressed tar.
fn pack(dir: &Path) -> Result<Vec<u8>, AgentError> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.follow_symlinks(false);
    tar.append_dir_all(".", dir).map_err(io)?;
    let gz = tar.into_inner().map_err(io)?;
    gz.finish().map_err(io)
}

/// The last stdout line that is a JSON object or array.
fn last_json(tail: &str) -> Option<Value> {
    tail.lines()
        .rev()
        .map(str::trim)
        .filter(|l| l.starts_with('{') || l.starts_with('['))
        .find_map(|l| serde_json::from_str(l).ok())
}

/// Packs and uploads the artifact directory, if the task names one; `false` when that failed.
async fn upload_artifact(http: &reqwest::Client, cfg: &AgentConfig, workdir: &Path) -> bool {
    let (Some(dir), Some(base)) = (cfg.artifact.as_deref(), cfg.callback.as_deref()) else {
        return true;
    };
    let path = workdir.join(dir);
    let packed = tokio::task::spawn_blocking(move || pack(&path))
        .await
        .map_err(io)
        .and_then(|r| r);
    let bytes = match packed {
        Ok(bytes) if bytes.len() <= MAX_ARTIFACT => bytes,
        Ok(_) => {
            tracing::warn!("runner agent: the artifact is larger than 256 MiB");
            return false;
        }
        Err(e) => {
            tracing::warn!(error = %e, "runner agent: packing the artifact failed");
            return false;
        }
    };
    let sent = http
        .post(format!("{}/artifact", base.trim_end_matches('/')))
        .bearer_auth(&cfg.token)
        .header("content-type", "application/gzip")
        .body(bytes)
        .send()
        .await;
    match sent {
        Ok(r) if r.status().is_success() => true,
        Ok(r) => {
            tracing::warn!(status = %r.status(), "runner agent: artifact upload refused");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "runner agent: artifact upload failed");
            false
        }
    }
}

/// Runs the task to completion; returns the exit code.
#[allow(
    clippy::too_many_lines,
    reason = "one linear lifecycle: checkout, spawn, pump output, artifact, push back, result"
)]
pub(crate) async fn run(
    cfg: &AgentConfig,
    workdir: &Path,
    cancel: CancellationToken,
) -> Result<i32, AgentError> {
    let http = client()?;
    if let Err(e) = checkout(cfg, workdir).await {
        let message = format!("could not check out the repository: {e}");
        let _ = post_json(
            &http,
            cfg,
            "log",
            &json!({ "lines": [{ "stream": "stderr", "text": message }] }),
        )
        .await;
        post_json(
            &http,
            cfg,
            "result",
            &json!({ "ok": false, "exit_code": 128, "output_tail": message, "json": null }),
        )
        .await?;
        return Ok(128);
    }
    tokio::fs::create_dir_all(workdir).await.map_err(io)?;
    if cfg.install_deps
        && let Err(message) = install(&http, cfg, workdir, &cancel).await
    {
        let _ = post_json(
            &http,
            cfg,
            "log",
            &json!({ "lines": [{ "stream": "stderr", "text": message }] }),
        )
        .await;
        post_json(
            &http,
            cfg,
            "result",
            &json!({ "ok": false, "exit_code": 1, "output_tail": message,
                     "json": failed_answer(None, "install-failed", &message) }),
        )
        .await?;
        return Ok(1);
    }

    let program = cfg.command.first().cloned().unwrap_or_else(|| "0".into());
    let spawned = tokio::process::Command::new(&program)
        .args(cfg.command.iter().skip(1))
        .current_dir(workdir)
        .env_clear()
        .envs(minimal_env(&cfg.program_env))
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            let message = format!("could not start `{program}`: {e}");
            let _ = post_json(
                &http,
                cfg,
                "log",
                &json!({ "lines": [{ "stream": "stderr", "text": message }] }),
            )
            .await;
            post_json(
                &http,
                cfg,
                "result",
                &json!({ "ok": false, "exit_code": 127, "output_tail": message, "json": null }),
            )
            .await?;
            return Ok(127);
        }
    };

    let (tx, mut rx) = mpsc::channel::<Line>(4096);
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(text)) = lines.next_line().await {
                if tx
                    .send(Line {
                        stream: "stdout",
                        text,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(text)) = lines.next_line().await {
                if tx
                    .send(Line {
                        stream: "stderr",
                        text,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    drop(tx);

    // Pump output: keep a bounded stdout tail, ship batches every half second.
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut batch: Vec<Value> = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let status = loop {
        tokio::select! {
            line = rx.recv() => match line {
                Some(line) => {
                    if line.stream == "stdout" {
                        tail.extend(line.text.as_bytes());
                        tail.push_back(b'\n');
                        let over = tail.len().saturating_sub(TAIL_BYTES);
                        tail.drain(..over);
                    }
                    batch.push(json!({ "stream": line.stream, "text": line.text }));
                    if batch.len() >= BATCH {
                        let lines = std::mem::take(&mut batch);
                        let _ = post_json(&http, cfg, "log", &json!({ "lines": lines })).await;
                    }
                }
                None => break child.wait().await.map_err(io)?,
            },
            _ = tick.tick() => {
                if !batch.is_empty() {
                    let lines = std::mem::take(&mut batch);
                    let _ = post_json(&http, cfg, "log", &json!({ "lines": lines })).await;
                }
            }
            () = cancel.cancelled() => {
                let _ = child.start_kill();
                break child.wait().await.map_err(io)?;
            }
        }
    };
    for r in readers {
        let _ = r.await;
    }
    if !batch.is_empty() {
        let _ = post_json(&http, cfg, "log", &json!({ "lines": batch })).await;
    }
    let code = status.code().unwrap_or(1);
    let ok = status.success() && !cancel.is_cancelled();
    let tail_text = String::from_utf8_lossy(&tail.into_iter().collect::<Vec<u8>>()).into_owned();

    let mut ok = ok && upload_artifact(&http, cfg, workdir).await;
    let mut tail_text = tail_text;
    let mut code = code;
    let mut answer = last_json(&tail_text);
    if ok {
        match push_back(cfg, workdir).await {
            Ok(result) => tracing::info!(%result, "push-back"),
            Err(e) => {
                // The change never reached the repository: the task did not do its job.
                tracing::warn!(error = %e, "push-back failed");
                let message = format!("the change could not be pushed to the repository: {e}");
                let _ = post_json(
                    &http,
                    cfg,
                    "log",
                    &json!({ "lines": [{ "stream": "stderr", "text": message }] }),
                )
                .await;
                tail_text.push_str(&message);
                answer = Some(failed_answer(answer, "push-failed", &message));
                ok = false;
                code = 1;
            }
        }
    }
    post_json(
        &http,
        cfg,
        "result",
        &json!({ "ok": ok, "exit_code": code, "output_tail": tail_text, "json": answer }),
    )
    .await?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn the_lockfile_picks_the_install() {
        let dir = std::env::temp_dir().join(format!("one-install-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = std::collections::BTreeMap::new();
        assert_eq!(
            super::install_command(&dir, &env),
            None,
            "no package.json, nothing to install"
        );
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let argv = super::install_command(&dir, &env).unwrap();
        assert!(argv[0].contains("npm") && argv.contains(&"--no-package-lock".to_owned()));
        assert!(argv.contains(&"--ignore-scripts".to_owned()));
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        let argv = super::install_command(&dir, &env).unwrap();
        assert!(argv[0].contains("pnpm") && argv.contains(&"--frozen-lockfile".to_owned()));
        assert!(argv.contains(&"--ignore-scripts".to_owned()));
        // Yarn Berry skips builds its own way.
        std::fs::remove_file(dir.join("pnpm-lock.yaml")).unwrap();
        std::fs::write(dir.join("yarn.lock"), "").unwrap();
        std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        let argv = super::install_command(&dir, &env).unwrap();
        assert!(argv.contains(&"--mode=skip-build".to_owned()), "{argv:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_runner_failure_says_why_in_the_answer() {
        let zero = serde_json::json!({ "ok": true, "exitCode": 0,
            "output": { "phase": "add", "package": "@ever-zero/x" } });
        let failed = super::failed_answer(Some(zero), "push-failed", "rejected");
        assert_eq!(failed["ok"], false);
        assert_eq!(
            failed["output"]["package"], "@ever-zero/x",
            "the framework's answer is kept"
        );
        assert_eq!(failed["output"]["error"], "push-failed");
        assert_eq!(failed["output"]["hint"], "rejected");
        let bare = super::failed_answer(None, "install-failed", "no npm");
        assert_eq!(bare["output"]["error"], "install-failed");
        assert_eq!(super::clip(&"x".repeat(5000)).chars().count(), 2001);
    }

    #[test]
    fn the_last_json_line_is_the_result() {
        let out = "building…\n{\"ok\":false}\nnoise\n{\"ok\":true,\"bundle\":{\"outputDir\":\"ever.output/\"}}\n";
        assert_eq!(
            super::last_json(out),
            Some(json!({"ok": true, "bundle": {"outputDir": "ever.output/"}}))
        );
        assert_eq!(super::last_json("no json here"), None);
    }

    #[test]
    fn artifacts_round_trip() {
        let dir = std::env::temp_dir().join(format!("one-pack-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(dir.join("server")).unwrap();
        std::fs::write(dir.join("server/index.mjs"), b"export {}").unwrap();
        let bytes = super::pack(&dir).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        let names: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.ends_with("server/index.mjs")),
            "{names:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
