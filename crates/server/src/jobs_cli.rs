//! `ever-one run <resource> -- <command…>` and `ever-one jobs runs|get|cancel` (spec 040 / H19
//! decision 19): one-off commands on a running platform, through `/v1/actions` as the API key's
//! account (`ONE_URL`, `ONE_API_KEY`): the same actions the routes under `/v1/jobs`, the
//! assistant and MCP run.
//!
//! `ever-one run` starts the run in the resource's current release, waits for it, prints the last
//! lines of its output and exits with the command's exit code (1 when the run ended without one:
//! canceled, timed out, not started). `--detach` prints the run's id and returns at once.
//! Otherwise exit codes as the rest of the CLI: 0 done, 1 refused, 2 an error.

use std::io::Write as _;
use std::time::Duration;

use clap::Subcommand;
use serde_json::{Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED, invoke};

/// A line on the standard output (the CLI's answer).
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// A line on the standard error (a refusal or an error).
macro_rules! say_err {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// How often `ever-one run` looks at its run.
const POLL: Duration = Duration::from_secs(2);

/// `ever-one jobs`.
#[derive(Debug, Subcommand)]
pub(crate) enum JobsAction {
    /// List the workspace's runs, newest first.
    Runs {
        /// Only this resource's (`res_…`).
        #[arg(long)]
        resource: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one run: its status, exit code and the last lines of its output.
    Get {
        /// The run (`jrn_…`).
        run: String,
    },
    /// Stop a run; an ended one stays as it ended.
    Cancel {
        /// The run (`jrn_…`).
        run: String,
    },
    /// List the workspace's jobs, newest first.
    List {
        /// Only this resource's (`res_…`).
        #[arg(long)]
        resource: Option<String>,
        /// Only the `failing`, `suspended` or `missed` ones.
        #[arg(long)]
        state: Option<String>,
        /// Print the JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one job: its schedule, how its newest run ended, and its next five occurrences.
    Show {
        /// The job (`job_…`).
        job: String,
    },
    /// Run a job now, once, as its release has it.
    Trigger {
        /// The job (`job_…`).
        job: String,
    },
    /// Suspend a scheduled job: it fires nothing until it is resumed.
    Suspend {
        /// The job (`job_…`).
        job: String,
    },
    /// Resume a suspended job from its next occurrence.
    Resume {
        /// The job (`job_…`).
        job: String,
    },
}

/// Prints `answer` as JSON.
fn print_json(answer: &Value) -> i32 {
    say!(
        "{}",
        serde_json::to_string_pretty(answer).unwrap_or_default()
    );
    EXIT_OK
}

/// `ever-one jobs list`: a line per job (id, name, schedule, state, newest run), or the JSON.
async fn list_jobs(resource: Option<String>, state: Option<String>, json: bool) -> i32 {
    let mut input = json!({});
    if let Some(r) = resource {
        input["resource"] = json!(r);
    }
    if let Some(s) = state {
        input["state"] = json!(s);
    }
    match call("jobs.list", &input).await {
        Ok(answer) if json => print_json(&answer),
        Ok(answer) => {
            for j in answer["jobs"].as_array().into_iter().flatten() {
                let state = if j["suspended"] == true {
                    "suspended"
                } else if j["consecutive_failures"].as_i64().unwrap_or(0) > 0 {
                    "failing"
                } else {
                    "ok"
                };
                say!(
                    "{} {} {} {} {}",
                    j["id"].as_str().unwrap_or_default(),
                    j["name"].as_str().unwrap_or_default(),
                    j["schedule"].as_str().unwrap_or("-"),
                    state,
                    j["last_status"].as_str().unwrap_or("-")
                );
            }
            EXIT_OK
        }
        Err(code) => code,
    }
}

/// What `ever-one run` asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunArgs {
    pub(crate) resource: String,
    pub(crate) process: Option<String>,
    pub(crate) timeout: Option<u32>,
    pub(crate) detach: bool,
    pub(crate) command: Vec<String>,
}

/// Runs `name` with `input`; prints a refusal; the answer when it was done.
async fn call(name: &str, input: &Value) -> Result<Value, i32> {
    match invoke(name, input).await {
        Ok((true, body)) => Ok(body),
        Ok((false, body)) => {
            say_err!("refused: {}", refusal(&body));
            Err(EXIT_REFUSED)
        }
        Err(e) => {
            say_err!("error: {e:#}");
            Err(EXIT_ERROR)
        }
    }
}

fn refusal(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["message"].as_str())
        .map_or_else(|| body.to_string(), str::to_owned)
}

/// The input of `jobs.run` for `args`.
pub(crate) fn run_input(args: &RunArgs) -> Value {
    let mut input = json!({ "resource": args.resource, "command": args.command });
    if let Some(p) = &args.process {
        input["process"] = json!(p);
    }
    if let Some(t) = args.timeout {
        input["timeout_s"] = json!(t);
    }
    input
}

/// The exit code `ever-one run` ends with for an ended run.
pub(crate) fn exit_of(run: &Value) -> i32 {
    match (run["status"].as_str(), run["exit_code"].as_i64()) {
        (Some("succeeded"), _) => EXIT_OK,
        (_, Some(code)) => i32::try_from(code).unwrap_or(EXIT_REFUSED),
        _ => EXIT_REFUSED,
    }
}

const ENDED: &[&str] = &[
    "succeeded",
    "failed",
    "timed_out",
    "canceled",
    "replaced",
    "skipped",
    "missed",
    "unknown",
];

/// `ever-one run <resource> [--process p] [--timeout s] [--detach] -- <command…>`.
pub(crate) async fn run(args: RunArgs) -> i32 {
    if args.command.is_empty() {
        say_err!("error: name the command after `--`");
        return EXIT_ERROR;
    }
    let started = match call("jobs.run", &run_input(&args)).await {
        Ok(answer) => answer,
        Err(code) => return code,
    };
    let Some(id) = started["id"].as_str().map(str::to_owned) else {
        say_err!("error: the platform answered no run id");
        return EXIT_ERROR;
    };
    if args.detach {
        say!("{id}");
        return EXIT_OK;
    }
    loop {
        let run = match call("jobs.runs.get", &json!({ "run": id })).await {
            Ok(run) => run,
            Err(code) => return code,
        };
        let status = run["status"].as_str().unwrap_or_default();
        if ENDED.contains(&status) {
            if let Some(tail) = run["tail"].as_str().filter(|t| !t.is_empty()) {
                say!("{tail}");
            }
            if status != "succeeded" {
                let why = run["error"]
                    .as_str()
                    .or_else(|| run["reason"].as_str())
                    .unwrap_or(status);
                say_err!("{id} {status}: {why}");
            }
            return exit_of(&run);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// `ever-one jobs …`.
pub(crate) async fn jobs(action: JobsAction) -> i32 {
    match action {
        JobsAction::Runs { resource, json } => {
            let mut input = json!({});
            if let Some(r) = resource {
                input["resource"] = json!(r);
            }
            match call("jobs.runs.list", &input).await {
                Ok(answer) if json => {
                    say!(
                        "{}",
                        serde_json::to_string_pretty(&answer).unwrap_or_default()
                    );
                    EXIT_OK
                }
                Ok(answer) => {
                    for r in answer["runs"].as_array().into_iter().flatten() {
                        say!(
                            "{} {} {} {}",
                            r["id"].as_str().unwrap_or_default(),
                            r["status"].as_str().unwrap_or_default(),
                            r["exit_code"]
                                .as_i64()
                                .map_or("-".into(), |c| c.to_string()),
                            r["resource_id"].as_str().unwrap_or_default()
                        );
                    }
                    EXIT_OK
                }
                Err(code) => code,
            }
        }
        JobsAction::Get { run } => match call("jobs.runs.get", &json!({ "run": run })).await {
            Ok(answer) => {
                say!(
                    "{}",
                    serde_json::to_string_pretty(&answer).unwrap_or_default()
                );
                EXIT_OK
            }
            Err(code) => code,
        },
        JobsAction::Cancel { run } => match call("jobs.cancel", &json!({ "run": run })).await {
            Ok(answer) => {
                say!(
                    "{} {}",
                    answer["id"].as_str().unwrap_or_default(),
                    answer["status"].as_str().unwrap_or_default()
                );
                EXIT_OK
            }
            Err(code) => code,
        },
        JobsAction::List {
            resource,
            state,
            json,
        } => list_jobs(resource, state, json).await,
        JobsAction::Show { job } => call("jobs.get", &json!({ "job": job }))
            .await
            .map_or_else(|code| code, |a| print_json(&a)),
        JobsAction::Trigger { job } => match call("jobs.trigger", &json!({ "job": job })).await {
            Ok(answer) => {
                say!("{}", answer["id"].as_str().unwrap_or_default());
                EXIT_OK
            }
            Err(code) => code,
        },
        JobsAction::Suspend { job } => call("jobs.suspend", &json!({ "job": job }))
            .await
            .map_or_else(|code| code, |a| print_json(&a)),
        JobsAction::Resume { job } => call("jobs.resume", &json!({ "job": job }))
            .await
            .map_or_else(|code| code, |a| print_json(&a)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{RunArgs, exit_of, run_input};

    #[test]
    fn a_run_asks_its_resource_command_process_and_timeout() {
        let args = RunArgs {
            resource: "res_1".into(),
            process: Some("worker".into()),
            timeout: Some(60),
            detach: false,
            command: vec!["./manage.py".into(), "migrate".into()],
        };
        assert_eq!(
            run_input(&args),
            json!({ "resource": "res_1", "command": ["./manage.py", "migrate"],
                    "process": "worker", "timeout_s": 60 })
        );
    }

    #[test]
    fn the_exit_code_is_the_commands_and_1_without_one() {
        assert_eq!(
            exit_of(&json!({ "status": "succeeded", "exit_code": 0 })),
            0
        );
        assert_eq!(exit_of(&json!({ "status": "failed", "exit_code": 3 })), 3);
        assert_eq!(
            exit_of(&json!({ "status": "failed", "exit_code": 137 })),
            137
        );
        assert_eq!(exit_of(&json!({ "status": "canceled" })), 1);
        assert_eq!(exit_of(&json!({ "status": "timed_out" })), 1);
    }
}
