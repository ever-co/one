//! Reading a manifest: JSON → the schema → the typed manifest → the cross-checks.
//!
//! The schema checks each field alone; [`cross_checks`] checks what one field says about another
//! (a route names a process that exists, a secret key is not also a `ConfigMap` key, no two
//! environments share a host, the secrets path is the repository's own, …), and [`conflicts`]
//! checks one app against the others loaded beside it (no host, repository or database claimed
//! twice). Every problem is collected, not just the first, each with its JSON Pointer. A message
//! never quotes a value that looks like a secret.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::manifest::{AppManifest, DatabaseMode, Env, Mode, Pooler};
use crate::render::image_alias;
use crate::schema::{Problem, child, manifest_schema};

/// The fleet's shared CNPG cluster, the only one its poolers (`pg-pooler-session`,
/// `pg-pooler-apps`) front.
pub const SHARED_CLUSTER: &str = "pg";

/// The longest Image Updater alias: its annotation `<alias>.update-strategy` is a Kubernetes
/// name of at most 63 characters, and `.update-strategy` takes 16 of them.
pub const MAX_IMAGE_ALIAS: usize = 47;

/// The OpenBao KV path the fleet keeps a repository's secrets at for `env`:
/// `github/<owner>/<name>/env/<branch>/secrets`. A manifest must use exactly this path, so it can
/// only ever read its own repository's secrets.
#[must_use]
pub fn fleet_secrets_path(repo: &str, env: Env) -> String {
    format!("github/{repo}/env/{}/secrets", env.branch())
}

/// What every database and role name of the app `id` starts with: the id, `-` turned into `_`.
#[must_use]
pub fn database_prefix(id: &str) -> String {
    id.replace('-', "_")
}

/// `name` is the app's own: the prefix itself, or the prefix and `_…`.
fn owns_pg_name(id: &str, name: &str) -> bool {
    let prefix = database_prefix(id);
    name == prefix
        || name
            .strip_prefix(prefix.as_str())
            .is_some_and(|rest| rest.starts_with('_'))
}

/// Parses and checks a manifest's text.
///
/// # Errors
/// Every problem found, each with its pointer.
pub fn parse_manifest(text: &str) -> Result<AppManifest, Vec<Problem>> {
    let value: Value = serde_json::from_str(text).map_err(|e| {
        vec![Problem::new(
            "",
            format!("not JSON: {e} (line {}, column {})", e.line(), e.column()),
        )]
    })?;
    check_manifest(&value)
}

/// Checks a manifest that is already JSON.
///
/// # Errors
/// Every problem found, each with its pointer.
pub fn check_manifest(value: &Value) -> Result<AppManifest, Vec<Problem>> {
    let schema = manifest_schema().map_err(|e| vec![Problem::new("", e)])?;
    let problems = schema.validate(value);
    if !problems.is_empty() {
        return Err(problems);
    }
    // The schema passed, so this only fails if the types and the schema disagree (a defect).
    let manifest: AppManifest = serde_json::from_value(value.clone()).map_err(|e| {
        vec![Problem::new(
            "",
            format!("the schema and the platform's types disagree: {e}"),
        )]
    })?;
    let problems = cross_checks(&manifest);
    if problems.is_empty() {
        Ok(manifest)
    } else {
        Err(problems)
    }
}

/// Words that mark a variable as a secret: such a name belongs in `secrets.keys`, never in the
/// `ConfigMap` (which anyone who can read the namespace's config can read).
const SECRET_WORDS: &[&str] = &[
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWD",
    "TOKEN",
    "TOKENS",
    "CREDENTIALS",
    "KEY",
    "KEYS",
    "DSN",
];

fn looks_secret(name: &str) -> bool {
    name.split('_').any(|word| SECRET_WORDS.contains(&word))
        || name.contains("PRIVATE_KEY")
        || name.contains("API_KEY")
        || name.contains("APIKEY")
}

/// Text that only appears inside a credential, and what it marks.
const SECRET_MARKS: &[(&str, &str)] = &[
    ("sk_live_", "a Stripe secret key"),
    ("sk_test_", "a Stripe secret key"),
    ("rk_live_", "a Stripe restricted key"),
    ("rk_test_", "a Stripe restricted key"),
    ("whsec_", "a Stripe webhook secret"),
    ("-----BEGIN", "a PEM block (a key or a certificate)"),
    ("ghp_", "a GitHub token"),
    ("github_pat_", "a GitHub token"),
    ("xoxb-", "a Slack token"),
    ("xoxp-", "a Slack token"),
];

/// What `value` looks like when it looks like a secret: a known credential prefix, or a URL with a
/// password in it.
fn secret_value(value: &str) -> Option<&'static str> {
    if let Some((_, kind)) = SECRET_MARKS.iter().find(|(mark, _)| value.contains(mark)) {
        return Some(kind);
    }
    url_with_password(value).then_some("a URL with a password in it")
}

/// What is wrong with a configuration value `name = value` that looks like a secret (spec 022's
/// version 2 checks use the version 1 rule): a secret-looking name, or a value that carries a
/// credential. A message never quotes the value.
pub(crate) fn secret_config(name: &str, value: &str) -> Option<String> {
    if looks_secret(name) {
        return Some(format!(
            "`{name}` looks like a secret: list it in `secrets.keys` instead"
        ));
    }
    secret_value(value).map(|kind| format!("`{name}` holds what looks like {kind}"))
}

/// A reference the shell or Kubernetes expands from another variable (`$(DB_PASSWORD)`,
/// `${DB_PASSWORD}`, `$DB_PASSWORD`), not a secret itself.
fn is_reference(text: &str) -> bool {
    text.starts_with('$')
}

/// Any `scheme://user:password@host` in `value` (an empty user, as in `redis://:pw@host`, too).
fn url_with_password(value: &str) -> bool {
    let mut rest = value;
    while let Some(at) = rest.find("://") {
        let after = &rest[at + 3..];
        let end = after
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(after.len());
        if let Some((userinfo, _)) = after[..end].rsplit_once('@')
            && let Some((_, password)) = userinfo.split_once(':')
            && !password.is_empty()
            && !is_reference(password)
        {
            return true;
        }
        rest = after;
    }
    false
}

/// A command-line flag whose name marks its value as a secret (`--api-key`, `--db_password`).
fn flag_looks_secret(flag: &str) -> bool {
    looks_secret(&flag.to_ascii_uppercase().replace('-', "_"))
}

/// A flag's value that would put a secret on the command line: not empty, not a reference to a
/// variable, not a file path.
fn carries_secret(value: &str) -> bool {
    !value.is_empty() && !is_reference(value) && !value.starts_with('/')
}

/// `command` and `args`: no secret-looking value, and no secret flag given its value inline
/// (`--password=…`, `--password …`). Anyone who can read the Deployment reads its arguments.
pub(crate) fn check_argv(at: &str, argv: &[String], out: &mut Vec<Problem>) {
    let mut secret_flag: Option<&str> = None;
    for (i, arg) in argv.iter().enumerate() {
        let here = child(at, &i.to_string());
        let waiting = secret_flag.take();
        if let Some(kind) = secret_value(arg) {
            out.push(Problem::new(
                here,
                format!(
                    "looks like {kind}: put it in OpenBao and pass it through a secret variable \
                     (`$(NAME)`)"
                ),
            ));
            continue;
        }
        if let Some(body) = arg.strip_prefix("--") {
            match body.split_once('=') {
                Some((flag, value)) if flag_looks_secret(flag) && carries_secret(value) => {
                    out.push(Problem::new(
                        here,
                        format!(
                            "`--{flag}=` puts a secret on the command line: pass it through a \
                             secret variable (`--{flag}=$(NAME)`)"
                        ),
                    ));
                }
                Some(_) => {}
                None => secret_flag = flag_looks_secret(body).then_some(body),
            }
        } else if let Some(flag) = waiting
            && carries_secret(arg)
        {
            out.push(Problem::new(
                here,
                format!(
                    "the value of `--{flag}` puts a secret on the command line: pass it through a \
                     secret variable (`$(NAME)`)"
                ),
            ));
        }
    }
}

/// What one field says about another.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one list of independent checks, each a few lines"
)]
pub fn cross_checks(app: &AppManifest) -> Vec<Problem> {
    let mut out = Vec::new();

    for (i, mode) in app.modes.iter().enumerate() {
        if *mode == Mode::PerTenant {
            out.push(Problem::new(
                child("/modes", &i.to_string()),
                "`per_tenant` is reserved: spec 021 deploys `global` apps only",
            ));
        }
    }

    // ── processes and images ────────────────────────────────────────────────
    let mut process_names = BTreeSet::new();
    for (i, process) in app.processes.iter().enumerate() {
        let at = child("/processes", &i.to_string());
        if !process_names.insert(process.name.as_str()) {
            out.push(Problem::new(
                child(&at, "name"),
                format!("a second process named `{}`", process.name),
            ));
        }
        if !app.images.contains_key(&process.image) {
            out.push(Problem::new(
                child(&at, "image"),
                format!("no image role `{}` in `images`", process.image),
            ));
        }
        let mut port_names = BTreeSet::new();
        let mut numbers = BTreeSet::new();
        for (j, port) in process.ports.iter().enumerate() {
            let here = child(&child(&at, "ports"), &j.to_string());
            if !port_names.insert(port.name.as_str()) {
                out.push(Problem::new(
                    child(&here, "name"),
                    format!("a second port named `{}`", port.name),
                ));
            }
            if !numbers.insert(port.port) {
                out.push(Problem::new(
                    child(&here, "port"),
                    format!("port {} is listed twice", port.port),
                ));
            }
        }
        if let Some(probes) = &process.probes {
            if process.ports.is_empty() {
                out.push(Problem::new(
                    child(&at, "probes"),
                    "a process without ports has no HTTP probes",
                ));
            } else if let Some(name) = &probes.port
                && process.port(name).is_none()
            {
                out.push(Problem::new(
                    child(&child(&at, "probes"), "port"),
                    format!("no port named `{name}` on process `{}`", process.name),
                ));
            }
        }
    }
    let mut repositories: BTreeMap<&str, &str> = BTreeMap::new();
    for (role, repository) in &app.images {
        let at = child("/images", role);
        if !app.processes.iter().any(|p| &p.image == role) {
            out.push(Problem::new(
                at.clone(),
                "no process runs this image (Image Updater would track it for nothing)",
            ));
        }
        let alias = image_alias(repository);
        if alias.chars().count() > MAX_IMAGE_ALIAS {
            out.push(Problem::new(
                at.clone(),
                format!(
                    "the repository's last segment is {} characters, at most {MAX_IMAGE_ALIAS}: it \
                     is the Image Updater's alias, and `<alias>.update-strategy` must fit a \
                     63-character Kubernetes annotation name",
                    alias.chars().count()
                ),
            ));
        }
        if let Some(other) = repositories.insert(repository.as_str(), role.as_str()) {
            out.push(Problem::new(
                at,
                format!("role `{other}` already names `{repository}`: one role per image"),
            ));
        }
    }

    // ── routes ──────────────────────────────────────────────────────────────
    let mut route_names = BTreeSet::new();
    // (host, path) → the route that serves it, across every environment: two Ingresses with the
    // same host and path collide in the one ingress controller, whatever their namespaces.
    let mut served: BTreeMap<(String, String), String> = BTreeMap::new();
    for (i, route) in app.routes.iter().enumerate() {
        let at = child("/routes", &i.to_string());
        if !route_names.insert(route.name.as_str()) {
            out.push(Problem::new(
                child(&at, "name"),
                format!("a second route named `{}`", route.name),
            ));
        }
        match app.process(&route.process) {
            None => out.push(Problem::new(
                child(&at, "process"),
                format!("no process named `{}`", route.process),
            )),
            Some(process) if process.port(&route.port).is_none() => out.push(Problem::new(
                child(&at, "port"),
                format!(
                    "process `{}` has no port named `{}`",
                    route.process, route.port
                ),
            )),
            Some(_) => {}
        }
        for (j, public) in route.public_paths.iter().enumerate() {
            if route.path != "/" && !public.starts_with(&route.path) {
                out.push(Problem::new(
                    child(&child(&at, "public_paths"), &j.to_string()),
                    format!("`{public}` is not under the route's path `{}`", route.path),
                ));
            }
        }
        if route.sse && route.body_limit.is_some() {
            out.push(Problem::new(
                child(&at, "body_limit"),
                "an SSE route takes no request bodies: drop `body_limit`",
            ));
        }
        if route.planned {
            continue;
        }
        for env in Env::ALL {
            let Some(host) = route.host.get(env) else {
                continue;
            };
            let key = (host.clone(), route.path.clone());
            if let Some(other) = served.get(&key) {
                out.push(Problem::new(
                    child(&child(&at, "host"), env.as_str()),
                    format!("{host}{} is already served by route `{other}`", route.path),
                ));
            } else {
                served.insert(key, format!("{} ({env})", route.name));
            }
        }
    }

    // ── configuration and secrets ───────────────────────────────────────────
    let secret_keys: BTreeSet<&str> = app
        .secrets
        .as_ref()
        .map_or_default(|s| s.keys.iter().map(String::as_str).collect());
    let mut config_names: Vec<(String, &str)> = Vec::new();
    for (scope, map) in [
        ("all", &app.env.all),
        ("dev", &app.env.dev),
        ("stage", &app.env.stage),
        ("prod", &app.env.prod),
    ] {
        for name in map.keys() {
            config_names.push((child(&child("/env", scope), name), name.as_str()));
        }
    }
    for (i, process) in app.processes.iter().enumerate() {
        let at = child("/processes", &i.to_string());
        for name in process.env.keys() {
            config_names.push((child(&child(&at, "env"), name), name.as_str()));
        }
        if let Some(command) = &process.command {
            check_argv(&child(&at, "command"), command, &mut out);
        }
        check_argv(&child(&at, "args"), &process.args, &mut out);
    }
    // Values are read from the manifest again (not from `config_names`) so a message can name
    // where a value sits without ever quoting it.
    let mut values: Vec<(String, &str)> = Vec::new();
    for (scope, map) in [
        ("all", &app.env.all),
        ("dev", &app.env.dev),
        ("stage", &app.env.stage),
        ("prod", &app.env.prod),
    ] {
        for (name, value) in map {
            values.push((child(&child("/env", scope), name), value.as_str()));
        }
    }
    for (i, process) in app.processes.iter().enumerate() {
        for (name, value) in &process.env {
            let at = child(&child(&child("/processes", &i.to_string()), "env"), name);
            values.push((at, value.as_str()));
        }
    }
    for (at, value) in values {
        if let Some(kind) = secret_value(value) {
            out.push(Problem::new(
                at,
                format!(
                    "the value looks like {kind}: put it in OpenBao and list its variable in \
                     `secrets.keys`"
                ),
            ));
        }
    }
    let pinned_url = app
        .database
        .as_ref()
        .filter(|d| d.pooler() != Pooler::Direct)
        .map(|d| d.url_key().to_owned());
    for (at, name) in &config_names {
        if secret_keys.contains(name) {
            out.push(Problem::new(
                at.clone(),
                format!("`{name}` is also a secret key: the ConfigMap would hide the secret"),
            ));
        } else if looks_secret(name) {
            out.push(Problem::new(
                at.clone(),
                format!("`{name}` looks like a secret: list it in `secrets.keys` instead"),
            ));
        }
        if pinned_url.as_deref() == Some(*name) {
            out.push(Problem::new(
                at.clone(),
                format!("`{name}` is set by the platform from the database's pooled URL"),
            ));
        }
    }
    if let Some(secrets) = &app.secrets {
        // The path is the repository's own, per branch: a manifest cannot point its
        // ExternalSecret at another app's secrets.
        for env in Env::ALL {
            let want = fleet_secrets_path(&app.repo, env);
            if secrets.path.get(env) != &want {
                out.push(Problem::new(
                    child("/secrets/path", env.as_str()),
                    format!(
                        "must be `{want}`, the fleet's path for `{}` on branch `{}`: any other \
                         path could read another app's secrets",
                        app.repo,
                        env.branch()
                    ),
                ));
            }
        }
    }

    // ── database ────────────────────────────────────────────────────────────
    if let Some(db) = &app.database {
        if !secret_keys.contains(db.url_key()) {
            out.push(Problem::new(
                if db.url_key.is_some() {
                    "/database/url_key"
                } else {
                    "/database"
                },
                format!(
                    "the database URL key `{}` is not in `secrets.keys`",
                    db.url_key()
                ),
            ));
        }
        if db.mode == DatabaseMode::OwnCluster {
            if db.cluster.is_none() {
                out.push(Problem::new(
                    "/database/cluster",
                    "an own cluster needs its name",
                ));
            }
            if matches!(db.pooler, Some(Pooler::Session | Pooler::Transaction)) {
                out.push(Problem::new(
                    "/database/pooler",
                    "the fleet's poolers serve the shared cluster only: use `direct`",
                ));
            }
        } else if db.cluster() != SHARED_CLUSTER && db.pooler() != Pooler::Direct {
            out.push(Problem::new(
                if db.pooler.is_some() {
                    "/database/pooler"
                } else {
                    "/database"
                },
                format!(
                    "the fleet's poolers front cluster `{SHARED_CLUSTER}` only: on cluster `{}` \
                     set `pooler` to `direct`",
                    db.cluster()
                ),
            ));
        }
        distinct_per_env(
            "/database/name",
            [&db.name.dev, &db.name.stage, &db.name.prod],
            "each environment needs its own database",
            &mut out,
        );
        // Every database and role is the app's own by name, so a manifest cannot claim (and, through
        // the CNPG `Database`, take the ownership of) another app's.
        let prefix = database_prefix(&app.id);
        for env in Env::ALL {
            let name = db.name.get(env);
            if !owns_pg_name(&app.id, name) {
                out.push(Problem::new(
                    child("/database/name", env.as_str()),
                    format!("`{name}` must be `{prefix}` or start with `{prefix}_` (the app's id)"),
                ));
            }
            if let Some(owner) = &db.owner {
                let owner = owner.get(env);
                if !owns_pg_name(&app.id, owner) {
                    out.push(Problem::new(
                        child("/database/owner", env.as_str()),
                        format!(
                            "`{owner}` must be `{prefix}` or start with `{prefix}_` (the app's id)"
                        ),
                    ));
                }
            }
        }
    }

    // ── identity ────────────────────────────────────────────────────────────
    if let Some(identity) = &app.identity {
        if let Some(key) = &identity.secret_key
            && !secret_keys.contains(key.as_str())
        {
            out.push(Problem::new(
                "/identity/secret_key",
                format!("`{key}` is not in `secrets.keys`"),
            ));
        }
        for (i, redirect) in identity.redirects.iter().enumerate() {
            let at = child(&child("/identity/redirects", &i.to_string()), "route");
            match app.route(&redirect.route) {
                None => out.push(Problem::new(
                    at,
                    format!("no route named `{}`", redirect.route),
                )),
                Some(route) if route.planned => out.push(Problem::new(
                    at,
                    format!("route `{}` is planned, not served", redirect.route),
                )),
                Some(_) => {}
            }
        }
    }

    out
}

fn distinct_per_env(at: &str, values: [&String; 3], message: &str, out: &mut Vec<Problem>) {
    for (i, env) in Env::ALL.iter().enumerate() {
        if values[..i].contains(&values[i]) {
            out.push(Problem::new(child(at, env.as_str()), message));
        }
    }
}

/// Every host an app names, served or planned, in any environment.
fn hosts_of(app: &AppManifest) -> BTreeSet<&str> {
    app.routes
        .iter()
        .flat_map(|r| Env::ALL.into_iter().filter_map(|e| r.host.get(e)))
        .map(String::as_str)
        .collect()
}

/// What `app` claims that another loaded app already has: its repository (and with it the
/// repository's secrets path), a host (served or planned: one ingress controller serves every
/// namespace, and the longest prefix wins), or a database or role on the same shared cluster.
/// An app in `others` with `app`'s id is skipped: it is the version being replaced.
#[must_use]
pub fn conflicts(app: &AppManifest, others: &[&AppManifest]) -> Vec<Problem> {
    let mut out = Vec::new();
    for other in others.iter().filter(|o| o.id != app.id) {
        if other.repo.eq_ignore_ascii_case(&app.repo) {
            out.push(Problem::new(
                "/repo",
                format!(
                    "`{}` is already the repository of app `{}`: two apps would share its secrets",
                    app.repo, other.id
                ),
            ));
        }
        let theirs = hosts_of(other);
        for (i, route) in app.routes.iter().enumerate() {
            for env in Env::ALL {
                if let Some(host) = route.host.get(env)
                    && theirs.contains(host.as_str())
                {
                    out.push(Problem::new(
                        child(
                            &child(&child("/routes", &i.to_string()), "host"),
                            env.as_str(),
                        ),
                        format!("`{host}` is already a host of app `{}`", other.id),
                    ));
                }
            }
        }
        if let (Some(mine), Some(theirs)) = (&app.database, &other.database)
            && mine.mode == DatabaseMode::SharedCluster
            && theirs.mode == DatabaseMode::SharedCluster
            && mine.cluster() == theirs.cluster()
        {
            let their_names: BTreeSet<&str> = Env::ALL
                .iter()
                .map(|e| theirs.name.get(*e).as_str())
                .collect();
            let their_owners: BTreeSet<&str> = Env::ALL.iter().map(|e| theirs.owner(*e)).collect();
            for env in Env::ALL {
                let name = mine.name.get(env);
                let taken = their_names.contains(name.as_str());
                if taken {
                    out.push(Problem::new(
                        child("/database/name", env.as_str()),
                        format!(
                            "database `{name}` on cluster `{}` already belongs to app `{}`",
                            mine.cluster(),
                            other.id
                        ),
                    ));
                }
                let owner = mine.owner(env);
                // A defaulted owner is the name, already reported when it collides.
                if their_owners.contains(owner) && !(mine.owner.is_none() && taken) {
                    out.push(Problem::new(
                        child(
                            if mine.owner.is_some() {
                                "/database/owner"
                            } else {
                                "/database/name"
                            },
                            env.as_str(),
                        ),
                        format!(
                            "role `{owner}` on cluster `{}` already owns app `{}`'s database",
                            mine.cluster(),
                            other.id
                        ),
                    ));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{check_manifest, conflicts, parse_manifest};
    use crate::manifest::AppManifest;

    fn good() -> Value {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../examples/apps/acme-shop.app.json");
        let text = std::fs::read_to_string(&path).expect("examples/apps/acme-shop.app.json");
        serde_json::from_str(&text).expect("the example is JSON")
    }

    fn problems(doc: &Value) -> Vec<String> {
        match check_manifest(doc) {
            Ok(_) => Vec::new(),
            Err(p) => p.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn the_acme_shop_example_is_valid() {
        let app = check_manifest(&good()).unwrap_or_else(|p| panic!("{p:#?}"));
        assert_eq!(app.id, "acme-shop");
        assert_eq!(app.processes[0].name, "server");
    }

    #[test]
    fn not_json_is_one_problem_with_its_position() {
        let p = parse_manifest("{ \"id\": ").unwrap_err();
        assert_eq!(p.len(), 1);
        assert!(p[0].message.contains("line 1"), "{p:?}");
    }

    /// Known-bad manifests: each mutation of the good one must fail with its own problem, so each
    /// check is shown able to fail (constitution VII: every absence assertion has a control).
    #[test]
    fn each_known_bad_manifest_fails_with_its_problem() {
        type Mutation = fn(&mut Value);
        let cases: Vec<(&str, Mutation, &str)> = vec![
            (
                "missing id",
                |m| {
                    m.as_object_mut().unwrap().remove("id");
                },
                "(document): missing required field `id`",
            ),
            (
                "unknown field",
                |m| m["colour"] = json!("blue"),
                "/colour: unknown field `colour`",
            ),
            (
                "bad id",
                |m| m["id"] = json!("Acme_Shop"),
                "/id: \"Acme_Shop\" does not match",
            ),
            (
                "version 2",
                |m| m["schema_version"] = json!(2),
                "/schema_version: must be 1",
            ),
            (
                "foreign image",
                |m| m["images"]["server"] = json!("docker.io/library/nginx"),
                "/images/server: \"docker.io/library/nginx\" does not match",
            ),
            (
                "tagged image",
                |m| m["images"]["server"] = json!("ghcr.io/ever-co/shop-server:dev"),
                "/images/server:",
            ),
            (
                "bad host",
                |m| m["routes"][0]["host"]["dev"] = json!("Shop Dev"),
                "/routes/0/host/dev: \"Shop Dev\" does not match",
            ),
            (
                "bad replicas",
                |m| m["processes"][0]["replicas"]["prod"] = json!(50),
                "/processes/0/replicas/prod: must be at most 20",
            ),
            (
                "bad quantity",
                |m| m["processes"][0]["resources"]["limits"]["memory"] = json!("lots"),
                "/processes/0/resources/limits/memory:",
            ),
            (
                "per tenant",
                |m| m["modes"] = json!(["global", "per_tenant"]),
                "/modes/1: `per_tenant` is reserved",
            ),
            (
                "missing image role",
                |m| m["processes"][0]["image"] = json!("web"),
                "/processes/0/image: no image role `web`",
            ),
            (
                "unused image",
                |m| m["images"]["worker"] = json!("ghcr.io/ever-co/shop-worker"),
                "/images/worker: no process runs this image",
            ),
            (
                "dangling route process",
                |m| m["routes"][0]["process"] = json!("api"),
                "/routes/0/process: no process named `api`",
            ),
            (
                "dangling route port",
                |m| m["routes"][0]["port"] = json!("metrics"),
                "/routes/0/port: process `server` has no port named `metrics`",
            ),
            (
                "duplicate port",
                |m| m["processes"][0]["ports"][1]["port"] = json!(8080),
                "/processes/0/ports/1/port: port 8080 is listed twice",
            ),
            (
                "probe port",
                |m| m["processes"][0]["probes"] = json!({ "port": "nope" }),
                "/processes/0/probes/port: no port named `nope`",
            ),
            (
                "host twice",
                |m| m["routes"][2]["host"]["stage"] = json!("shop-dev.example.com"),
                "/routes/2/host/stage: shop-dev.example.com/ is already served by route `web (dev)`",
            ),
            (
                "public path outside",
                |m| m["routes"][1]["public_paths"] = json!(["/hooks/x"]),
                "/routes/1/public_paths/0: `/hooks/x` is not under the route's path `/v1/live`",
            ),
            (
                "sse body limit",
                |m| m["routes"][1]["body_limit"] = json!("1m"),
                "/routes/1/body_limit: an SSE route takes no request bodies",
            ),
            (
                "secret in env",
                |m| m["env"]["all"]["ACME_SHOP_STRIPE_SECRET_KEY"] = json!("sk_live_x"),
                "/env/all/ACME_SHOP_STRIPE_SECRET_KEY: `ACME_SHOP_STRIPE_SECRET_KEY` is also a secret key",
            ),
            (
                "secret-looking env",
                |m| m["env"]["dev"]["ACME_SHOP_API_TOKEN"] = json!("x"),
                "/env/dev/ACME_SHOP_API_TOKEN: `ACME_SHOP_API_TOKEN` looks like a secret",
            ),
            (
                "pinned database url",
                |m| m["processes"][0]["env"]["DATABASE_URL_X"] = json!("x"),
                "",
            ),
            (
                "database url in env",
                |m| {
                    let keys = m["secrets"]["keys"].as_array_mut().unwrap();
                    keys.retain(|k| k != "DATABASE_URL");
                    m["processes"][0]["env"]["DATABASE_URL"] = json!("postgres://x");
                },
                "/processes/0/env/DATABASE_URL: `DATABASE_URL` is set by the platform",
            ),
            (
                "database url not a secret",
                |m| {
                    m["secrets"]["keys"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|k| k != "DATABASE_URL");
                },
                "/database: the database URL key `DATABASE_URL` is not in `secrets.keys`",
            ),
            (
                "shared secrets path",
                |m| m["secrets"]["path"]["prod"] = m["secrets"]["path"]["dev"].clone(),
                "/secrets/path/prod: must be `github/acme/shop/env/main/secrets`, the fleet's path for `acme/shop` on branch `main`",
            ),
            (
                "another repository's secrets",
                |m| m["secrets"]["path"]["dev"] = json!("github/ever-co/one/env/develop/secrets"),
                "/secrets/path/dev: must be `github/acme/shop/env/develop/secrets`",
            ),
            (
                "another branch's secrets",
                |m| m["secrets"]["path"]["stage"] = json!("github/acme/shop/env/main/secrets"),
                "/secrets/path/stage: must be `github/acme/shop/env/stage/secrets`",
            ),
            (
                "the repository moves the path with it",
                |m| m["repo"] = json!("acme/shop-fork"),
                "/secrets/path/dev: must be `github/acme/shop-fork/env/develop/secrets`",
            ),
            (
                "another app's database",
                |m| m["database"]["name"]["prod"] = json!("ever_one"),
                "/database/name/prod: `ever_one` must be `acme_shop` or start with `acme_shop_`",
            ),
            (
                "a database that only looks like the app's",
                |m| m["database"]["name"]["prod"] = json!("acme_shopping_prod"),
                "/database/name/prod: `acme_shopping_prod` must be `acme_shop`",
            ),
            (
                "the bare prefix is the app's",
                |m| m["database"]["name"]["prod"] = json!("acme_shop"),
                "",
            ),
            (
                "another app's role",
                |m| {
                    m["database"]["owner"] = json!({ "dev": "acme_shop_dev", "stage": "acme_shop_stage", "prod": "ever_one" });
                },
                "/database/owner/prod: `ever_one` must be `acme_shop` or start with `acme_shop_`",
            ),
            (
                "a pooler in front of another shared cluster",
                |m| m["database"]["cluster"] = json!("pg2"),
                "/database/pooler: the fleet's poolers front cluster `pg` only: on cluster `pg2` set `pooler` to `direct`",
            ),
            (
                "the default pooler in front of another shared cluster",
                |m| {
                    m["database"]["cluster"] = json!("pg2");
                    m["database"].as_object_mut().unwrap().remove("pooler");
                },
                "/database: the fleet's poolers front cluster `pg` only",
            ),
            (
                "another shared cluster, direct",
                |m| {
                    m["database"]["cluster"] = json!("pg2");
                    m["database"]["pooler"] = json!("direct");
                },
                "",
            ),
            (
                "a line break in the name",
                |m| m["name"] = json!("Shop\nnamespace: argocd\n#"),
                "/name: \"Shop\\nnamespace: argocd\\n#\" does not match",
            ),
            (
                "a carriage return in the description",
                |m| m["description"] = json!("Pays.\rnamespace: argocd"),
                "/description: ",
            ),
            (
                "a next-line character in the title (a YAML 1.1 line break)",
                |m| m["catalog"]["title"] = json!("Shop\u{85}namespace: argocd"),
                "/catalog/title: ",
            ),
            (
                "a line separator in the tagline",
                |m| m["catalog"]["tagline"] = json!("Shop\u{2028}namespace: argocd"),
                "/catalog/tagline: ",
            ),
            (
                "a tab in the name",
                |m| m["name"] = json!("Ever\tPay"),
                "/name: ",
            ),
            (
                "punctuation and accents stay allowed",
                |m| m["name"] = json!("Acme Shop: paiement à la seconde (beta) — “live”"),
                "",
            ),
            (
                "a double hyphen in a port name",
                |m| {
                    m["processes"][0]["ports"][0]["name"] = json!("a--b");
                    m["processes"][0]["probes"]["port"] = json!("a--b");
                    for i in [0, 1, 3] {
                        m["routes"][i]["port"] = json!("a--b");
                    }
                },
                "/processes/0/ports/0/name: \"a--b\" does not match",
            ),
            (
                "a port name ending in a hyphen",
                |m| m["processes"][0]["ports"][1]["name"] = json!("admin-"),
                "/processes/0/ports/1/name: \"admin-\" does not match",
            ),
            (
                "an image alias too long for its annotation",
                |m| m["images"]["server"] = json!(format!("ghcr.io/ever-co/{}", "p".repeat(48))),
                "/images/server: the repository's last segment is 48 characters, at most 47",
            ),
            (
                "the longest image alias",
                |m| m["images"]["server"] = json!(format!("ghcr.io/ever-co/{}", "p".repeat(47))),
                "",
            ),
            (
                "two roles, one repository",
                |m| {
                    m["images"]["worker"] = json!("ghcr.io/ever-co/shop-server");
                    let mut worker = m["processes"][0].clone();
                    worker["name"] = json!("worker");
                    worker["image"] = json!("worker");
                    m["processes"].as_array_mut().unwrap().push(worker);
                },
                "/images/worker: role `server` already names `ghcr.io/ever-co/shop-server`",
            ),
            (
                "a dot in a route path",
                |m| m["routes"][1]["path"] = json!("/v1/li.ve"),
                "/routes/1/path: \"/v1/li.ve\" does not match",
            ),
            (
                "a tilde in a route path",
                |m| m["routes"][1]["path"] = json!("/~live"),
                "/routes/1/path: \"/~live\" does not match",
            ),
            (
                "a dot in a probe path stays allowed",
                |m| m["health"]["liveness"] = json!("/health.json"),
                "",
            ),
            (
                "a KEY variable",
                |m| m["env"]["dev"]["ACME_SHOP_STRIPE_KEY"] = json!("x"),
                "/env/dev/ACME_SHOP_STRIPE_KEY: `ACME_SHOP_STRIPE_KEY` looks like a secret",
            ),
            (
                "a DSN variable",
                |m| m["env"]["all"]["SENTRY_DSN"] = json!("https://sentry.example/1"),
                "/env/all/SENTRY_DSN: `SENTRY_DSN` looks like a secret",
            ),
            (
                "a Stripe key under an innocent name",
                |m| m["env"]["prod"]["ACME_SHOP_STRIPE_MODE"] = json!("sk_live_abc123"),
                "/env/prod/ACME_SHOP_STRIPE_MODE: the value looks like a Stripe secret key",
            ),
            (
                "a restricted key",
                |m| m["env"]["all"]["ACME_SHOP_CHECKOUT"] = json!("rk_live_abc123"),
                "/env/all/ACME_SHOP_CHECKOUT: the value looks like a Stripe restricted key",
            ),
            (
                "a test key",
                |m| m["env"]["dev"]["ACME_SHOP_CHECKOUT"] = json!("sk_test_abc123"),
                "/env/dev/ACME_SHOP_CHECKOUT: the value looks like a Stripe secret key",
            ),
            (
                "a URL with a password",
                |m| m["env"]["all"]["REDIS_URL"] = json!("redis://:hunter2@redis:6379"),
                "/env/all/REDIS_URL: the value looks like a URL with a password in it",
            ),
            (
                "a URL with a user and a password",
                |m| {
                    m["env"]["all"]["ACME_SHOP_UPSTREAM"] =
                        json!("https://ada:hunter2@example.com/x");
                },
                "/env/all/ACME_SHOP_UPSTREAM: the value looks like a URL with a password in it",
            ),
            (
                "a URL with a user only",
                |m| m["env"]["all"]["ACME_SHOP_UPSTREAM"] = json!("https://ada@example.com/x"),
                "",
            ),
            (
                "a PEM block pinned on a process",
                |m| {
                    m["processes"][0]["env"]["ACME_SHOP_CA"] =
                        json!("-----BEGIN PRIVATE KEY-----\nabc\n");
                },
                "/processes/0/env/ACME_SHOP_CA: the value looks like a PEM block",
            ),
            (
                "a Stripe key in an argument",
                |m| m["processes"][0]["args"] = json!(["serve", "--rail=sk_test_abc123"]),
                "/processes/0/args/1: looks like a Stripe secret key",
            ),
            (
                "a secret flag with its value inline",
                |m| m["processes"][0]["args"] = json!(["serve", "--db-password=hunter2"]),
                "/processes/0/args/1: `--db-password=` puts a secret on the command line",
            ),
            (
                "a secret flag and its value",
                |m| m["processes"][0]["args"] = json!(["serve", "--api-key", "abc123"]),
                "/processes/0/args/2: the value of `--api-key` puts a secret on the command line",
            ),
            (
                "a URL with a password in the command",
                |m| m["processes"][0]["command"] = json!(["psql", "postgres://u:pw@h:5432/db"]),
                "/processes/0/command/1: looks like a URL with a password in it",
            ),
            (
                "secrets passed through variables and files stay allowed",
                |m| {
                    m["processes"][0]["command"] =
                        json!(["psql", "postgres://u:$(PGPASSWORD)@h:5432/db"]);
                    m["processes"][0]["args"] = json!([
                        "serve",
                        "--api-key",
                        "$(ACME_SHOP_API_KEY)",
                        "--db-password=$(DB_PASSWORD)",
                        "--token-file",
                        "/run/secrets/token",
                        "--roles",
                        "api"
                    ]);
                },
                "",
            ),
            (
                "shared database",
                |m| m["database"]["name"]["stage"] = json!("acme_shop_dev"),
                "/database/name/stage: each environment needs its own database",
            ),
            (
                "own cluster pooler",
                |m| {
                    m["database"]["mode"] = json!("own-cluster");
                    m["database"]["pooler"] = json!("session");
                },
                "/database/pooler: the fleet's poolers serve the shared cluster only",
            ),
            (
                "own cluster name",
                |m| {
                    m["database"]["mode"] = json!("own-cluster");
                    m["database"].as_object_mut().unwrap().remove("cluster");
                    m["database"].as_object_mut().unwrap().remove("pooler");
                },
                "/database/cluster: an own cluster needs its name",
            ),
            (
                "client secret not a secret",
                |m| m["identity"]["secret_key"] = json!("ACME_SHOP_OIDC_X"),
                "/identity/secret_key: `ACME_SHOP_OIDC_X` is not in `secrets.keys`",
            ),
            (
                "redirect to nowhere",
                |m| m["identity"]["redirects"][0]["route"] = json!("docs"),
                "/identity/redirects/0/route: no route named `docs`",
            ),
            (
                "redirect to planned",
                |m| m["identity"]["redirects"][0]["route"] = json!("mcp"),
                "/identity/redirects/0/route: route `mcp` is planned",
            ),
            (
                "catalog status",
                |m| m["catalog"]["status"] = json!("ga"),
                "/catalog/status: must be one of \"soon\", \"beta\", \"live\"",
            ),
        ];
        for (name, mutate, want) in cases {
            let mut doc = good();
            mutate(&mut doc);
            let found = problems(&doc);
            if want.is_empty() {
                // A control: a near miss that must stay valid.
                assert!(found.is_empty(), "{name}: {found:#?}");
                continue;
            }
            assert!(
                found.iter().any(|p| p.starts_with(want)),
                "{name}: wanted {want:?}, got {found:#?}"
            );
        }
    }

    /// A refusal never repeats the secret it refuses: the whole list of problems is searched.
    #[test]
    fn a_secret_value_is_never_quoted_back() {
        let secrets = [
            "sk_live_abc123zz",
            "rk_test_abc123zz",
            "whsec_abc123zz",
            "hunter2zz",
            "-----BEGIN RSA PRIVATE KEY-----",
        ];
        let mut doc = good();
        doc["env"]["all"]["ACME_SHOP_A"] = json!(secrets[0]);
        doc["env"]["dev"]["ACME_SHOP_B"] = json!(secrets[1]);
        doc["processes"][0]["env"]["ACME_SHOP_C"] = json!(secrets[2]);
        doc["processes"][0]["args"] = json!([
            "serve",
            format!("--db-password={}", secrets[3]),
            "--token",
            secrets[3],
            format!("redis://:{}@redis:6379", secrets[3]),
        ]);
        doc["processes"][0]["command"] = json!([format!("{}\nabc", secrets[4])]);
        let found = problems(&doc);
        assert!(found.len() >= 6, "{found:#?}");
        let all = found.join("\n");
        for secret in secrets {
            assert!(!all.contains(secret), "{secret:?} is quoted in {all}");
        }
        assert!(!all.contains("abc123"), "{all}");
    }

    fn other_app(id: &str) -> Value {
        let mut doc = good();
        let repo = format!("ever-co/{id}");
        let prefix = id.replace('-', "_");
        doc["id"] = json!(id);
        doc["repo"] = json!(repo);
        for (env, branch) in [("dev", "develop"), ("stage", "stage"), ("prod", "main")] {
            doc["secrets"]["path"][env] = json!(format!("github/{repo}/env/{branch}/secrets"));
            doc["database"]["name"][env] = json!(format!("{prefix}_{env}"));
        }
        for route in doc["routes"].as_array_mut().unwrap() {
            for env in ["dev", "stage", "prod"] {
                if let Some(host) = route["host"].get_mut(env) {
                    *host = json!(format!("{id}-{}", host.as_str().unwrap()));
                }
            }
        }
        doc
    }

    fn conflicts_of(doc: &Value, others: &[&Value]) -> Vec<String> {
        let app = check_manifest(doc).unwrap_or_else(|p| panic!("{p:#?}"));
        let others: Vec<AppManifest> = others
            .iter()
            .map(|o| check_manifest(o).unwrap_or_else(|p| panic!("{p:#?}")))
            .collect();
        let refs: Vec<&AppManifest> = others.iter().collect();
        conflicts(&app, &refs)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn an_app_cannot_claim_what_another_loaded_app_has() {
        let shop = good();
        // A control: an app of its own (repository, hosts, databases) conflicts with nothing,
        // and an app is never compared with itself (the version being replaced).
        let mine = other_app("acme-tips");
        assert_eq!(conflicts_of(&mine, &[&shop]), Vec::<String>::new());
        assert_eq!(conflicts_of(&shop, &[&shop]), Vec::<String>::new());

        let mut thief = other_app("acme-tips");
        thief["routes"][2]["host"]["prod"] = json!("shop-admin.example.com");
        thief["routes"][3]["host"]["prod"] = json!("shop-mcp.example.com");
        let found = conflicts_of(&thief, &[&shop]);
        for want in [
            "/routes/2/host/prod: `shop-admin.example.com` is already a host of app `acme-shop`",
            // A planned host is claimed too.
            "/routes/3/host/prod: `shop-mcp.example.com` is already a host of app `acme-shop`",
        ] {
            assert!(found.iter().any(|p| p == want), "{want}: {found:#?}");
        }

        let mut same_repo = other_app("acme-tips");
        same_repo["repo"] = json!("Acme/Shop");
        for (env, branch) in [("dev", "develop"), ("stage", "stage"), ("prod", "main")] {
            same_repo["secrets"]["path"][env] =
                json!(format!("github/Acme/Shop/env/{branch}/secrets"));
        }
        let found = conflicts_of(&same_repo, &[&shop]);
        assert!(
            found.iter().any(|p| p
                .starts_with("/repo: `Acme/Shop` is already the repository of app `acme-shop`")),
            "{found:#?}"
        );

        // Ids that are prefixes of each other pass the prefix rule, so the loaded set is what
        // keeps `acme-shop-dev` off `acme-shop`'s dev database and role.
        let mut lookalike = other_app("acme-shop-dev");
        lookalike["database"]["name"]["dev"] = json!("acme_shop_dev");
        let found = conflicts_of(&lookalike, &[&shop]);
        assert!(
            found.iter().any(|p| p
                == "/database/name/dev: database `acme_shop_dev` on cluster `pg` already belongs to app `acme-shop`"),
            "{found:#?}"
        );
        lookalike["database"]["name"]["dev"] = json!("acme_shop_dev_dev");
        lookalike["database"]["owner"] = json!({ "dev": "acme_shop_dev", "stage": "acme_shop_dev_s", "prod": "acme_shop_dev_p" });
        let found = conflicts_of(&lookalike, &[&shop]);
        assert!(
            found.iter().any(|p| p
                == "/database/owner/dev: role `acme_shop_dev` on cluster `pg` already owns app `acme-shop`'s database"),
            "{found:#?}"
        );
        // On another cluster the same names are other databases.
        lookalike["database"]["cluster"] = json!("pg2");
        lookalike["database"]["pooler"] = json!("direct");
        assert_eq!(conflicts_of(&lookalike, &[&shop]), Vec::<String>::new());
    }

    /// The manifests the PR's independent review crafted against the first build: each now fails
    /// with the problem it was written to slip through.
    #[test]
    fn the_review_manifests_are_refused() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/review");
        let cases: [(&str, &[&str]); 5] = [
            (
                "name-injects-yaml.app.json",
                &["/name: \"Shop\\nnamespace: argocd\\nnamePrefix: x-\\n#\" does not match"],
            ),
            (
                "another-apps-secrets.app.json",
                &[
                    "/secrets/path/dev: must be `github/acme/shop/env/develop/secrets`",
                    "/secrets/path/stage: must be `github/acme/shop/env/stage/secrets`",
                    "/secrets/path/prod: must be `github/acme/shop/env/main/secrets`",
                ],
            ),
            (
                "secret-values.app.json",
                &[
                    "/env/all/ACME_SHOP_STRIPE_KEY: `ACME_SHOP_STRIPE_KEY` looks like a secret",
                    "/env/all/ACME_SHOP_STRIPE_KEY: the value looks like a Stripe secret key",
                    "/env/all/REDIS_URL: the value looks like a URL with a password in it",
                ],
            ),
            (
                "pooler-on-another-cluster.app.json",
                &["/database/pooler: the fleet's poolers front cluster `pg` only"],
            ),
            (
                "kubernetes-names.app.json",
                &["/processes/0/ports/0/name: \"a--b\" does not match"],
            ),
        ];
        for (file, wants) in cases {
            let text = std::fs::read_to_string(dir.join(file)).expect("a review fixture");
            let found: Vec<String> = match parse_manifest(&text) {
                Ok(_) => Vec::new(),
                Err(p) => p.iter().map(ToString::to_string).collect(),
            };
            for want in wants {
                assert!(
                    found.iter().any(|p| p.starts_with(want)),
                    "{file}: wanted {want:?}, got {found:#?}"
                );
            }
            let all = found.join("\n");
            assert!(
                !all.contains("hunter2") && !all.contains("abc123"),
                "{file}: {all}"
            );
        }
        // The schema's problems stop the cross-checks, so the same manifest with its port names
        // repaired shows the second thing it slipped through: an Image Updater alias too long.
        let text = std::fs::read_to_string(dir.join("kubernetes-names.app.json"))
            .expect("a review fixture")
            .replace("a--b", "http");
        let found: Vec<String> = parse_manifest(&text)
            .err()
            .unwrap_or_default()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            found.iter().any(|p| p.starts_with(
                "/images/server: the repository's last segment is 100 characters, at most 47"
            )),
            "{found:#?}"
        );
    }
}
