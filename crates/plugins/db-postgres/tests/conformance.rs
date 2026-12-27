//! `database-engine` conformance on a real PostgreSQL (spec 035 / H14 A-H14-1, A-H14-4, A-H14-5,
//! A-H14-6, A-H14-16).
//!
//! The harness runs the compiled workload as a container of its own (`docker run`): the image by
//! digest, the driver's `postgresql.conf` and `pg_hba.conf` mounted read-only, the environment
//! with references resolved from the harness's store, `/dev/shm` as the workload asks. Ops run
//! through `docker exec … psql` on the container's socket, as a target's `exec` runs them; a
//! login is tried over TCP inside the container, where `pg_hba.conf` asks for its password.
//!
//! Opt-in: `ONE_PG_CONFORMANCE=docker` runs it (each scenario starts and removes its own
//! container); without it every scenario says it skips (R144). `ONE_PG_CONFORMANCE_VERSION` and
//! `ONE_PG_CONFORMANCE_FLAVOUR` pick another major or flavour than the catalogue's default.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a harness: a failed expect is the test failing"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ever_one_database_engine_api::conformance::{Action, Harness};
use ever_one_database_engine_api::{DatabaseEngine, DbCtx, DbSpec, EngineOp};
use ever_one_deploy_api::workload::{SecretRef, Workload};
use ever_one_plugin_db_postgres::PostgresEngine;
use ever_one_plugin_db_postgres::engine::ADMIN;

static RUNS: AtomicU64 = AtomicU64::new(0);

/// One scenario's PostgreSQL.
struct Docker {
    engine: Arc<dyn DatabaseEngine>,
    /// The container's name (`one-pgconf-<pid>-<n>`).
    name: String,
    /// Where the driver's files are written for the container to mount.
    dir: PathBuf,
    /// The harness's secret store, by reference name.
    secrets: Mutex<BTreeMap<String, String>>,
}

impl Docker {
    fn new() -> Self {
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let name = format!("one-pgconf-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            engine: Arc::new(PostgresEngine::new().unwrap()),
            name,
            dir,
            secrets: Mutex::new(BTreeMap::new()),
        }
    }

    fn value(&self, reference: &SecretRef) -> String {
        self.secrets
            .lock()
            .unwrap()
            .get(&reference.name)
            .cloned()
            .unwrap_or_default()
    }

    /// `docker exec` in the container, `stdin` fed; the exit status and both outputs.
    fn docker_exec(&self, env: &[(String, String)], argv: &[&str], stdin: &str) -> (bool, String) {
        let mut cmd = Command::new("docker");
        cmd.arg("exec").arg("-i");
        for (k, v) in env {
            cmd.arg("-e").arg(format!("{k}={v}"));
        }
        cmd.arg(&self.name).args(argv);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("docker");
        {
            use std::io::Write as _;
            let mut input = child.stdin.take().unwrap();
            input.write_all(stdin.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    /// A psql script from an op's statements: a meta-command or a `\gexec` line stands as it is,
    /// any other statement gets its `;` (how a target's `exec` feeds `Sql` ops).
    fn script(statements: &[String]) -> String {
        statements
            .iter()
            .map(|s| {
                if s.starts_with('\\') || s.ends_with("\\gexec") {
                    format!("{s}\n")
                } else {
                    format!("{s};\n")
                }
            })
            .collect()
    }
}

impl Drop for Docker {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[async_trait]
impl Harness for Docker {
    fn engine(&self) -> Arc<dyn DatabaseEngine> {
        self.engine.clone()
    }

    /// The catalogue's default, or `ONE_PG_CONFORMANCE_VERSION` and `ONE_PG_CONFORMANCE_FLAVOUR`.
    fn spec(&self) -> DbSpec {
        let mut spec = DbSpec::of("postgres");
        spec.version = std::env::var("ONE_PG_CONFORMANCE_VERSION").ok();
        spec.flavour = std::env::var("ONE_PG_CONFORMANCE_FLAVOUR").ok();
        spec
    }

    /// The contract's context with the platform's credentials named, and planted: a scenario that
    /// compiles without setting its own (`compiles_to_a_running_instance`) still starts a
    /// superuser with a password, as the `databases` plugin always gives one (decision 15).
    fn cx(&self) -> DbCtx {
        let mut cx = ever_one_database_engine_api::testing::test_cx("pgconf");
        let mut store = self.secrets.lock().unwrap();
        for (what, slot) in [
            ("admin", &mut cx.credentials.admin),
            ("monitor", &mut cx.credentials.monitor),
        ] {
            let reference = SecretRef::named(format!("harness/{what}"));
            store
                .entry(reference.name.clone())
                .or_insert_with(|| format!("Harness{what}{}", std::process::id()));
            *slot = Some(reference);
        }
        cx
    }

    async fn put_secret(&self, reference: &SecretRef, value: &str) {
        self.secrets
            .lock()
            .unwrap()
            .insert(reference.name.clone(), value.to_owned());
    }

    async fn start(&self, workload: &Workload, _cx: &DbCtx) -> Result<(), String> {
        let process = workload.processes.first().ok_or("no process")?;
        let mut cmd = Command::new("docker");
        cmd.args(["run", "-d", "--name", &self.name]);
        for file in &process.files {
            let local = self
                .dir
                .join(file.mount_path.trim_start_matches('/').replace('/', "_"));
            std::fs::write(&local, file.content.clone().unwrap_or_default())
                .map_err(|e| e.to_string())?;
            cmd.arg("--mount").arg(format!(
                "type=bind,source={},target={},readonly",
                local.display(),
                file.mount_path
            ));
        }
        for var in &process.env {
            let value = match (&var.value, &var.secret_ref) {
                (Some(v), _) => v.clone(),
                (None, Some(reference)) => self.value(reference),
                _ => String::new(),
            };
            cmd.arg("-e").arg(format!("{}={value}", var.name));
        }
        if let Some(shm) = process.runtime.as_ref().and_then(|r| r.shm_mib) {
            cmd.arg(format!("--shm-size={shm}m"));
        }
        let image = format!(
            "{}/{}@{}",
            process.image.registry, process.image.repository, process.image.digest
        );
        cmd.arg(image).args(&process.args);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "docker run: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        // The health check the driver names, until it passes (the first run's initdb).
        let check = self.engine.health_check(&self.spec()).argv;
        let check: Vec<&str> = check.iter().map(String::as_str).collect();
        for _ in 0..180 {
            if self.docker_exec(&[], &check, "").0 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let logs = Command::new("docker")
            .args(["logs", "--tail", "40", &self.name])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
            .unwrap_or_default();
        Err(format!("never ready: {logs}"))
    }

    async fn exec(&self, op: &EngineOp) -> Result<String, String> {
        let env: Vec<(String, String)> = op
            .env_refs()
            .iter()
            .map(|(k, r)| (k.clone(), self.value(r)))
            .collect();
        let (ok, out) = match op {
            EngineOp::Sql {
                statements,
                database,
                ..
            } => {
                let db = database.as_deref().unwrap_or("postgres");
                self.docker_exec(
                    &env,
                    &[
                        "psql",
                        "-X",
                        "-q",
                        "-v",
                        "ON_ERROR_STOP=1",
                        "-U",
                        ADMIN,
                        "-d",
                        db,
                    ],
                    &Self::script(statements),
                )
            }
            EngineOp::Cli { argv, .. } => {
                let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
                self.docker_exec(&env, &argv, "")
            }
        };
        if ok { Ok(out) } else { Err(out) }
    }

    async fn can(
        &self,
        login: &str,
        password: &SecretRef,
        database: &str,
        action: Action,
    ) -> Result<bool, String> {
        // A table the platform's superuser made, which the roles' default privileges cover.
        let (made, why) = self.docker_exec(
            &[],
            &[
                "psql",
                "-X",
                "-q",
                "-U",
                ADMIN,
                "-d",
                database,
                "-c",
                "CREATE TABLE IF NOT EXISTS conformance_rows (x int)",
            ],
            "",
        );
        if !made {
            return Err(format!("the test table: {why}"));
        }
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let statement = match action {
            Action::Connect => "SELECT 1".to_owned(),
            Action::Select => "SELECT count(*) FROM conformance_rows".to_owned(),
            Action::Dml => "INSERT INTO conformance_rows VALUES (1)".to_owned(),
            Action::Ddl => format!("CREATE TABLE conformance_ddl_{n} (x int)"),
        };
        let (ok, _) = self.docker_exec(
            &[("PGPASSWORD".to_owned(), self.value(password))],
            &[
                "psql",
                "-X",
                "-q",
                "-v",
                "ON_ERROR_STOP=1",
                "-h",
                "127.0.0.1",
                "-U",
                login,
                "-d",
                database,
                "-c",
                &statement,
            ],
            "",
        );
        Ok(ok)
    }

    async fn advance(&self, seconds: u64) {
        tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
    }
}

ever_one_database_engine_api::database_engine_conformance!(async {
    (std::env::var("ONE_PG_CONFORMANCE").as_deref() == Ok("docker")).then(Docker::new)
});
