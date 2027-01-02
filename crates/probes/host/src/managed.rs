//! The [`Managed`] probe: programs a process manager keeps alive (supervisor, PM2), read from
//! the managers' own files.

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_discovery_api::{Host, Item, Probe, Skip, kinds, redact};
use serde_json::Value;

use crate::text::{MAX_NAME, MAX_TEXT, clip, command, found_by, program, some_text, stem};

/// The most processes one scan reports.
pub const MAX_PROCESSES: usize = 1_000;

/// The most environment names kept of one process.
const MAX_ENV: usize = 100;

/// Supervisor's include directories and the suffix of the files it reads there.
const SUPERVISOR_DIRS: &[(&str, &str)] = &[
    ("/etc/supervisor/conf.d", ".conf"),
    ("/etc/supervisord.d", ".ini"),
];

/// Supervisor's main files (Red Hat's, then Debian's).
const SUPERVISOR_FILES: &[&str] = &["/etc/supervisord.conf", "/etc/supervisor/supervisord.conf"];

/// Programs under a process manager (probe id `processes`), as items of kind
/// [`kinds::PROCESS`], all in [`ever_one_discovery_api::State::Unknown`] (the files do not say
/// whether the program runs).
///
/// - **Supervisor:** `/etc/supervisor/conf.d/*.conf`, `/etc/supervisord.d/*.ini`,
///   `/etc/supervisord.conf` and `/etc/supervisor/supervisord.conf` (`[include]` is not
///   followed). Each `[program:<name>]` section is an item with the native name
///   `supervisor/<name>`; attrs `manager: "supervisor"`, `command` (redacted), `program` (the
///   executable's base name), `working_dir` (`directory=`), `user`, `autostart` (default `true`),
///   `source` (the file) and `env` (the names of the `environment=` entries, never their values).
///   A program defined twice is taken from the first file.
/// - **PM2:** `/root/.pm2/dump.pm2` and `/home/<user>/.pm2/dump.pm2` (a JSON array of processes;
///   a `PM2_HOME` elsewhere is not looked for). Each process is an item with the native name
///   `pm2/<user>/<name>`; attrs `manager: "pm2"`, `script` (`pm_exec_path`), `working_dir`
///   (`pm_cwd`), `interpreter` (`exec_interpreter`), `exec_mode`, `instances`, `user`, `source`
///   and `env` (the **names** of the `env` object). The dump holds the value of every variable
///   of the process, at the top level and in `env`: only the fields named here are read.
/// - **Bounds:** at most [`MAX_PROCESSES`] items, 100 environment names per item, strings of at
///   most 500 characters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Managed;

/// One `[program:<name>]` section of a supervisor file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Program {
    pub(crate) name: String,
    pub(crate) command: Option<String>,
    pub(crate) directory: Option<String>,
    pub(crate) user: Option<String>,
    pub(crate) autostart: bool,
    /// The `environment=` entries as written (`KEY="value"`); only their names leave the probe.
    pub(crate) environment: Vec<String>,
}

/// The programs of the supervisor file `text` (an INI file: `key=value` or `key: value`, `;` and
/// `#` comment lines, ` ;` inline comments, indented continuation lines, case-insensitive keys).
pub(crate) fn parse_supervisor(text: &str) -> Vec<Program> {
    let mut programs: Vec<Program> = Vec::new();
    let mut in_program = false;
    let mut last_key: Option<String> = None;
    let mut values: Vec<(String, String)> = Vec::new();
    let mut flush = |name: Option<String>, values: &mut Vec<(String, String)>| {
        if let Some(name) = name {
            programs.push(program_of(name, values));
        }
        values.clear();
    };
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = strip_inline_comment(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if raw.starts_with([' ', '\t']) {
            // A continuation of the value before it.
            if let (true, Some(key)) = (in_program, &last_key)
                && let Some((_, value)) = values.iter_mut().rev().find(|(k, _)| k == key)
            {
                value.push(' ');
                value.push_str(trimmed);
            }
            continue;
        }
        if let Some(header) = trimmed.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            flush(current.take(), &mut values);
            current = header
                .trim()
                .strip_prefix("program:")
                .and_then(|name| some_text(name, MAX_NAME));
            in_program = current.is_some();
            last_key = None;
            continue;
        }
        let Some(at) = trimmed.find(['=', ':']) else {
            continue;
        };
        let (key, value) = trimmed.split_at(at);
        let key = key.trim().to_ascii_lowercase();
        let value = value.get(1..).unwrap_or_default().trim().to_owned();
        if in_program {
            values.push((key.clone(), value));
            last_key = Some(key);
        }
    }
    flush(current, &mut values);
    programs
}

fn strip_inline_comment(line: &str) -> &str {
    line.find(" ;")
        .or_else(|| line.find("\t;"))
        .map_or(line, |at| line.get(..at).unwrap_or(line))
}

fn program_of(name: String, values: &[(String, String)]) -> Program {
    // ConfigParser keeps the last assignment of a key.
    let get = |key: &str| {
        values
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    Program {
        name,
        command: get("command").and_then(|c| some_text(c, usize::MAX)),
        directory: get("directory").and_then(|d| some_text(d, MAX_TEXT)),
        user: get("user").and_then(|u| some_text(u, MAX_TEXT)),
        autostart: get("autostart").is_none_or(truthy),
        environment: get("environment").map_or_default(split_environment),
    }
}

/// Supervisor's booleans.
fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "false" | "no" | "off" | "0"
    )
}

/// The entries of `environment=KEY="v,1",KEY2=v2`: split at commas outside quotes.
pub(crate) fn split_environment(value: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in value.chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                current.push(c);
            }
            (Some(open), _) if c == open => {
                quote = None;
                current.push(c);
            }
            (None, ',') => entries.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    entries.push(current);
    entries
        .into_iter()
        .map(|entry| entry.trim().to_owned())
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// One process of a PM2 dump, with the environment reduced to names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pm2App {
    pub(crate) name: String,
    pub(crate) script: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) interpreter: Option<String>,
    pub(crate) exec_mode: Option<String>,
    pub(crate) instances: Option<Value>,
    /// The names of the `env` object, as [`redact::variables`] carries them.
    pub(crate) env: Vec<Value>,
}

/// The processes of the PM2 dump `text`; nothing when it is not a JSON array.
pub(crate) fn parse_pm2_dump(text: &str) -> Vec<Pm2App> {
    let Ok(Value::Array(apps)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    apps.iter()
        .take(MAX_PROCESSES)
        .filter_map(|app| {
            let field = |name: &str| {
                app.get(name)
                    .and_then(Value::as_str)
                    .and_then(|v| some_text(v, MAX_TEXT))
            };
            let env: Vec<Value> = app
                .get("env")
                .and_then(Value::as_object)
                .map_or_default(|env| redact::variables(env.keys().map(String::as_str), MAX_ENV));
            Some(Pm2App {
                name: app
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(|v| some_text(v, MAX_NAME))?,
                script: field("pm_exec_path"),
                cwd: field("pm_cwd"),
                interpreter: field("exec_interpreter"),
                exec_mode: field("exec_mode"),
                instances: app
                    .get("instances")
                    .filter(|v| v.is_number() || v.is_string())
                    .map(|v| v.as_str().map_or_else(|| v.clone(), |s| clip(s, 32).into())),
                env,
            })
        })
        .collect()
}

/// The items one scan builds, with their keys, up to [`MAX_PROCESSES`].
#[derive(Default)]
struct Found {
    keys: BTreeSet<String>,
    items: Vec<Item>,
}

impl Found {
    fn push(&mut self, item: Item) {
        if self.items.len() < MAX_PROCESSES && self.keys.insert(item.key.clone()) {
            self.items.push(item);
        }
    }

    fn supervisor(&mut self, host: &Host, source: &str) -> bool {
        let Some(text) = host.read(source) else {
            return false;
        };
        for found in parse_supervisor(&text) {
            let env = redact::variables(found.environment.iter().map(String::as_str), MAX_ENV);
            let exec = found.command.as_deref();
            self.push(
                Item::new(
                    kinds::PROCESS,
                    &format!("supervisor/{}", found.name),
                    found.name.clone(),
                )
                .attr("manager", "supervisor")
                .attr("command", exec.map(|c| command(c, MAX_TEXT)))
                .attr("program", exec.and_then(program))
                .attr("working_dir", found.directory)
                .attr("user", found.user)
                .attr("autostart", found.autostart)
                .attr("source", clip(source, MAX_TEXT))
                .attr("env", (!env.is_empty()).then_some(Value::Array(env))),
            );
        }
        true
    }

    fn pm2(&mut self, host: &Host, source: &str, user: &str) -> bool {
        let Some(text) = host.read(source) else {
            return false;
        };
        for app in parse_pm2_dump(&text) {
            let env = app.env;
            self.push(
                Item::new(
                    kinds::PROCESS,
                    &format!("pm2/{user}/{}", app.name),
                    app.name.clone(),
                )
                .attr("manager", "pm2")
                .attr("script", app.script)
                .attr("working_dir", app.cwd)
                .attr("interpreter", app.interpreter)
                .attr("exec_mode", app.exec_mode)
                .attr("instances", app.instances)
                .attr("user", clip(user, MAX_TEXT))
                .attr("source", clip(source, MAX_TEXT))
                .attr("env", (!env.is_empty()).then_some(Value::Array(env))),
            );
        }
        true
    }
}

#[async_trait]
impl Probe for Managed {
    fn id(&self) -> &'static str {
        "processes"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        let mut found = Found::default();
        let mut read_any = false;
        for (dir, suffix) in SUPERVISOR_DIRS {
            for name in host.list(dir) {
                if stem(&name, suffix).is_some() {
                    read_any |= found.supervisor(host, &format!("{dir}/{name}"));
                }
            }
        }
        for file in SUPERVISOR_FILES {
            read_any |= found.supervisor(host, file);
        }
        read_any |= found.pm2(host, "/root/.pm2/dump.pm2", "root");
        for user in host.list("/home") {
            read_any |= found.pm2(host, &format!("/home/{user}/.pm2/dump.pm2"), &user);
        }
        if !read_any {
            return Err(Skip::because("no supervisor or PM2 files"));
        }
        Ok(found_by(found.items, self.id()))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::{Host, Item, Probe, State};
    use serde_json::json;

    use super::{Managed, Program, parse_pm2_dump, parse_supervisor, split_environment};
    use crate::testing::{fixture, put};

    const SUPERVISOR: &str = "; supervisor config\n\
        [supervisord]\n\
        logfile=/var/log/supervisor/supervisord.log\n\
        \n\
        [program:web]\n\
        command = /srv/shop/venv/bin/gunicorn shop.wsgi --bind 127.0.0.1:8000 ; inline comment\n\
        directory=/srv/shop\n\
        User=shop\n\
        autostart=false\n\
        environment=DJANGO_SETTINGS_MODULE=\"shop.settings\",\n\
        \x20   DATABASE_PASSWORD=\"hunter2,with,commas\",\n\
        \x20   PORT=8000\n\
        \n\
        [program:worker]\n\
        command: /srv/shop/venv/bin/celery -A shop worker\n\
        # autostart=false is commented out\n\
        \n\
        [group:shop]\n\
        programs=web,worker\n";

    #[test]
    fn supervisor_programs() {
        assert_eq!(
            parse_supervisor(SUPERVISOR),
            vec![
                Program {
                    name: "web".into(),
                    command: Some(
                        "/srv/shop/venv/bin/gunicorn shop.wsgi --bind 127.0.0.1:8000".into()
                    ),
                    directory: Some("/srv/shop".into()),
                    user: Some("shop".into()),
                    autostart: false,
                    environment: vec![
                        "DJANGO_SETTINGS_MODULE=\"shop.settings\"".into(),
                        "DATABASE_PASSWORD=\"hunter2,with,commas\"".into(),
                        "PORT=8000".into(),
                    ],
                },
                Program {
                    name: "worker".into(),
                    command: Some("/srv/shop/venv/bin/celery -A shop worker".into()),
                    directory: None,
                    user: None,
                    autostart: true,
                    environment: vec![],
                },
            ]
        );
        assert_eq!(
            parse_supervisor("[supervisord]\nnodaemon=true\n"),
            [] as [crate::managed::Program; 0]
        );
    }

    #[test]
    fn environment_entries_split_outside_quotes() {
        assert_eq!(
            split_environment("A=\"1,2\",B='x,y', C=3,"),
            vec!["A=\"1,2\"", "B='x,y'", "C=3"]
        );
        assert_eq!(split_environment(""), [] as [String; 0]);
    }

    const PM2: &str = r#"[
      {
        "name": "api",
        "pm_exec_path": "/home/deploy/api/dist/main.js",
        "pm_cwd": "/home/deploy/api",
        "exec_interpreter": "node",
        "exec_mode": "cluster_mode",
        "instances": 4,
        "args": ["--token", "hunter2-arg"],
        "STRIPE_SECRET_KEY": "hunter2-top",
        "env": {"DB_PASSWORD": "hunter2-pm2", "NODE_ENV": "production"}
      },
      {"pm_exec_path": "/no/name.js"},
      {"name": "cron-job", "pm_exec_path": "/home/deploy/jobs/run.py", "exec_interpreter": "python3", "instances": "max"}
    ]"#;

    #[test]
    fn pm2_dumps_keep_names_of_variables_only() {
        let apps = parse_pm2_dump(PM2);
        assert_eq!(apps.len(), 2, "a process without a name is left out");
        let api = &apps[0];
        assert_eq!(api.name, "api");
        assert_eq!(api.script.as_deref(), Some("/home/deploy/api/dist/main.js"));
        assert_eq!(api.cwd.as_deref(), Some("/home/deploy/api"));
        assert_eq!(api.interpreter.as_deref(), Some("node"));
        assert_eq!(api.exec_mode.as_deref(), Some("cluster_mode"));
        assert_eq!(api.instances, Some(json!(4)));
        assert_eq!(
            api.env,
            vec![
                json!({"name": "DB_PASSWORD", "secret": true}),
                json!({"name": "NODE_ENV", "secret": false}),
            ]
        );
        assert_eq!(apps[1].instances, Some(json!("max")));
        assert!(!format!("{apps:?}").contains("hunter2"));
        assert_eq!(
            parse_pm2_dump("{\"name\": \"x\"}"),
            [] as [crate::managed::Pm2App; 0]
        );
        assert_eq!(
            parse_pm2_dump("not json"),
            [] as [crate::managed::Pm2App; 0]
        );
    }

    fn find<'a>(items: &'a [Item], key: &str) -> &'a Item {
        items.iter().find(|item| item.key == key).unwrap()
    }

    #[tokio::test]
    async fn a_scan_reads_supervisor_and_pm2_files() {
        let root = fixture("managed-scan");
        put(&root, "/etc/supervisor/conf.d/shop.conf", SUPERVISOR);
        put(
            &root,
            "/etc/supervisor/conf.d/notes.txt",
            "[program:ignored]\ncommand=/bin/true\n",
        );
        put(
            &root,
            "/etc/supervisord.d/queue.ini",
            "[program:queue]\ncommand=/usr/bin/php artisan queue:work\nuser=www\n\
             [program:web]\ncommand=/second/definition\n",
        );
        put(
            &root,
            "/etc/supervisord.conf",
            "[program:main]\ncommand=/opt/main/run\n",
        );
        put(&root, "/home/deploy/.pm2/dump.pm2", PM2);
        put(
            &root,
            "/root/.pm2/dump.pm2",
            r#"[{"name": "admin", "pm_exec_path": "/root/admin.js"}]"#,
        );
        put(&root, "/home/empty/.keep", "");

        let items = Managed.scan(&Host::at(&root)).await.unwrap();
        let mut keys: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "process:pm2/deploy/api",
                "process:pm2/deploy/cron-job",
                "process:pm2/root/admin",
                "process:supervisor/main",
                "process:supervisor/queue",
                "process:supervisor/web",
                "process:supervisor/worker",
            ]
        );
        assert!(
            items
                .iter()
                .all(|item| item.state == State::Unknown && item.probe == "processes")
        );
        let web = find(&items, "process:supervisor/web");
        assert_eq!(
            serde_json::to_value(&web.attrs).unwrap(),
            json!({
                "manager": "supervisor",
                "command": "/srv/shop/venv/bin/gunicorn shop.wsgi --bind 127.0.0.1:8000",
                "program": "gunicorn",
                "working_dir": "/srv/shop",
                "user": "shop",
                "autostart": false,
                "source": "/etc/supervisor/conf.d/shop.conf",
                "env": [
                    {"name": "DATABASE_PASSWORD", "secret": true},
                    {"name": "DJANGO_SETTINGS_MODULE", "secret": false},
                    {"name": "PORT", "secret": false},
                ],
            }),
            "the first definition of a program wins"
        );
        let api = find(&items, "process:pm2/deploy/api");
        assert_eq!(
            serde_json::to_value(&api.attrs).unwrap(),
            json!({
                "manager": "pm2",
                "script": "/home/deploy/api/dist/main.js",
                "working_dir": "/home/deploy/api",
                "interpreter": "node",
                "exec_mode": "cluster_mode",
                "instances": 4,
                "user": "deploy",
                "source": "/home/deploy/.pm2/dump.pm2",
                "env": [
                    {"name": "DB_PASSWORD", "secret": true},
                    {"name": "NODE_ENV", "secret": false},
                ],
            })
        );
        let text = serde_json::to_string(&items).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_host_without_process_managers_is_skipped() {
        let root = fixture("managed-none");
        assert!(Managed.scan(&Host::at(&root)).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
