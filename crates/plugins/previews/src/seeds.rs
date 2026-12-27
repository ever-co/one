//! The seed hook (spec 033 decision 18, A-H12-7).
//!
//! A preview's seed is an H10 release command on one of its app instances:
//!
//! - `post`, so it runs after the template's own `pre` commands (its migrations) and after the
//!   switch; `first` for `when: created` (the instance's first deployment) and `every` for
//!   `every_deploy`; `fail`, so a failing seed fails the deployment, and the preview with it.
//! - **Which instance**: among the template's `app` resources by name, the first that runs
//!   the named process (an app without `processes` runs one, named after it); the first app when
//!   the seed names no process. With none, the preview fails at `plan` (`seed-no-app`).
//! - **When it is added**: to the instance's spec as the instance is made, after the
//!   template's own commands. A preview made before the settings named a seed keeps its spec.
//! - **Its data** reaches it as a plain variable, which the command reads itself:
//!   `EVER_SEED_FILE` (a path in the repository) or `EVER_SEED_OBJECT` (a key of the project's
//!   storage).
//! - **A failure** fails the preview `seed-failed: …` with the command's last lines on its page;
//!   the pull request's comment shows the code only.

use serde_json::{Map, Value, json};

use crate::settings::{Seed, SeedData, SeedWhen};

/// The release command's name.
pub const COMMAND: &str = "preview-seed";

/// How many release commands a spec holds (`deploy.schema.json`).
pub const MAX_RELEASE_COMMANDS: usize = 10;

/// The variable naming the repository file a seed loads.
pub const FILE_ENV: &str = "EVER_SEED_FILE";

/// The variable naming the storage object a seed loads.
pub const OBJECT_ENV: &str = "EVER_SEED_OBJECT";

/// Whether an app's `spec` runs a process named `process`; `name` is the app's.
fn runs(name: &str, spec: &Value, process: &str) -> bool {
    match spec.get("processes").and_then(Value::as_array) {
        Some(list) if !list.is_empty() => list.iter().any(|p| p["name"] == process),
        _ => name == process,
    }
}

/// The app (of `apps`, as name and spec) the seed runs on, or why none.
///
/// # Errors
/// No app, or none that runs the named process (`seed-no-app`).
pub fn target<'a>(seed: &Seed, apps: &[(&'a str, &Value)]) -> Result<&'a str, String> {
    let mut apps = apps.to_vec();
    apps.sort_by_key(|(name, _)| *name);
    let found = match seed.process.as_deref() {
        Some(process) => apps.iter().find(|(name, spec)| runs(name, spec, process)),
        None => apps.first(),
    };
    found.map(|(name, _)| *name).ok_or_else(|| {
        seed.process.as_deref().map_or_else(
            || "seed-no-app: the template environment has no app to run the seed".to_owned(),
            |process| {
                format!(
                    "seed-no-app: no app of the template environment runs the process \
                     `{process}` the seed names"
                )
            },
        )
    })
}

/// The release command (decision 18).
#[must_use]
pub fn command(seed: &Seed) -> Value {
    let mut env = Map::new();
    match &seed.data {
        SeedData::None => {}
        SeedData::RepoFile { path } => {
            env.insert(FILE_ENV.to_owned(), json!(path));
        }
        SeedData::Object { key } => {
            env.insert(OBJECT_ENV.to_owned(), json!(key));
        }
    }
    let mut command = json!({
        "name": COMMAND,
        "phase": "post",
        "when": match seed.when {
            SeedWhen::Created => "first",
            SeedWhen::EveryDeploy => "every",
        },
        "command": seed.command,
        "env": env,
        "timeout_seconds": seed.timeout_seconds,
        "on_failure": "fail",
    });
    if let Some(process) = &seed.process {
        command["process"] = json!(process);
    }
    command
}

/// The overrides of the seed's instance: `base` (its source's, when it has one) and the release
/// commands: the template's own, without one of the seed's name, then the seed's (a merge patch
/// replaces a list whole).
///
/// # Errors
/// The template already has as many release commands as a spec holds (`seed-no-room`).
pub fn overrides(
    name: &str,
    spec: &Value,
    seed: &Seed,
    base: Option<Value>,
) -> Result<Value, String> {
    let mut commands: Vec<Value> = spec
        .pointer("/deploy/release_commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    commands.retain(|c| c["name"] != COMMAND);
    if commands.len() >= MAX_RELEASE_COMMANDS {
        return Err(format!(
            "seed-no-room: `{name}` has {MAX_RELEASE_COMMANDS} release commands already, the most \
             a spec holds"
        ));
    }
    commands.push(command(seed));
    let mut out = match base {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let deploy = out
        .entry("deploy")
        .or_insert_with(|| Value::Object(Map::new()));
    if !deploy.is_object() {
        *deploy = Value::Object(Map::new());
    }
    deploy["release_commands"] = Value::Array(commands);
    Ok(Value::Object(out))
}

/// The group's reason when an instance's failure `why` is its seed's: `seed-failed`, with the
/// command's own words (its exit and last lines).
#[must_use]
pub fn failure(instance: &str, why: &str) -> Option<String> {
    let marker = format!("release_command_failed: {COMMAND} ");
    let at = why.find(&marker)?;
    Some(format!(
        "seed-failed: the seed on {instance} failed {}",
        &why[at + marker.len()..]
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{COMMAND, command, failure, overrides, target};
    use crate::settings::{Seed, SeedData, SeedWhen};

    fn seed(process: Option<&str>, when: SeedWhen, data: SeedData) -> Seed {
        Seed {
            command: vec!["./seed".into(), "--small".into()],
            process: process.map(str::to_owned),
            when,
            timeout_seconds: 900,
            data,
        }
    }

    #[test]
    fn the_seed_runs_on_the_first_app_that_has_its_process() {
        let web = json!({ "image": "x", "processes": [{ "name": "web" }, { "name": "jobs" }] });
        let api = json!({ "image": "x" });
        let apps: [(&str, &Value); 2] = [("web", &web), ("api", &api)];
        let any = seed(None, SeedWhen::Created, SeedData::None);
        assert_eq!(target(&any, &apps), Ok("api"), "the first by name");
        let jobs = seed(Some("jobs"), SeedWhen::Created, SeedData::None);
        assert_eq!(target(&jobs, &apps), Ok("web"));
        let own = seed(Some("api"), SeedWhen::Created, SeedData::None);
        assert_eq!(
            target(&own, &apps),
            Ok("api"),
            "an app without processes runs one named after it"
        );
        let nope = seed(Some("nope"), SeedWhen::Created, SeedData::None);
        assert!(
            target(&nope, &apps)
                .unwrap_err()
                .starts_with("seed-no-app: ")
        );
        assert!(target(&any, &[]).unwrap_err().starts_with("seed-no-app: "));
    }

    #[test]
    fn the_seed_is_a_post_release_command_that_fails_the_deployment() {
        let once = command(&seed(
            None,
            SeedWhen::Created,
            SeedData::RepoFile {
                path: "db/seed.sql".into(),
            },
        ));
        assert_eq!(
            once,
            json!({ "name": COMMAND, "phase": "post", "when": "first",
                    "command": ["./seed", "--small"], "env": { "EVER_SEED_FILE": "db/seed.sql" },
                    "timeout_seconds": 900, "on_failure": "fail" })
        );
        let always = command(&seed(
            Some("jobs"),
            SeedWhen::EveryDeploy,
            SeedData::Object {
                key: "seeds/small.sql".into(),
            },
        ));
        assert_eq!(always["when"], "every");
        assert_eq!(always["process"], "jobs");
        assert_eq!(
            always["env"],
            json!({ "EVER_SEED_OBJECT": "seeds/small.sql" })
        );
        let parsed = ever_one_resources_api::deploy::DeployPolicy::of(
            &json!({ "deploy": { "release_commands": [once, always] } }),
        );
        assert!(parsed.is_ok(), "H10 reads it: {parsed:?}");
    }

    #[test]
    fn the_seed_comes_after_the_templates_own_commands() {
        let spec = json!({ "deploy": { "rollout": { "verify_seconds": 0 }, "release_commands": [
            { "name": "migrate", "phase": "pre", "command": ["migrate"] },
            { "name": COMMAND, "phase": "post", "command": ["old"] },
        ] } });
        let s = seed(None, SeedWhen::Created, SeedData::None);
        let source = json!({ "source": { "auto": "off" } });
        let out = overrides("web", &spec, &s, Some(source)).unwrap();
        assert_eq!(out["source"], json!({ "auto": "off" }), "the source's kept");
        let names: Vec<&str> = out["deploy"]["release_commands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(names, ["migrate", COMMAND]);
        assert_eq!(out["deploy"]["release_commands"][1]["command"][0], "./seed");
        assert!(
            out["deploy"].get("rollout").is_none(),
            "a merge patch: the rest of the template's block stays as it is"
        );
        assert!(overrides("web", &json!({}), &s, None).is_ok());
        let full: Vec<Value> = (0..10)
            .map(|i| json!({ "name": format!("c{i}"), "phase": "pre", "command": ["x"] }))
            .collect();
        let err = overrides(
            "web",
            &json!({ "deploy": { "release_commands": full } }),
            &s,
            None,
        )
        .unwrap_err();
        assert!(err.starts_with("seed-no-room: `web`"), "{err}");
    }

    #[test]
    fn only_the_seeds_failure_is_a_seed_failure() {
        let why = "its deployment failed: release_command_failed: preview-seed (exit 1)\nboom \
                   (no earlier release to roll back to)";
        let reason = failure("res_1", why).unwrap();
        assert!(
            reason.starts_with("seed-failed: the seed on res_1 failed (exit 1)\nboom"),
            "{reason}"
        );
        assert_eq!(
            failure(
                "res_1",
                "its deployment failed: release_command_failed: migrate (exit 1)"
            ),
            None
        );
    }
}
