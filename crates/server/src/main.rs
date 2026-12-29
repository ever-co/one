//! `ever-one` — the Ever One binary.
//!
//! ```text
//! ever-one serve [--with-worker]   API + SPA + real-time on $ONE_BIND (default 0.0.0.0:8080)
//! ever-one worker                  outbox dispatcher + job queue + schedules
//! ever-one migrate                 apply core + plugin migrations and exit
//! ever-one db-roles <action>       per-plugin database roles: plan, apply, bootstrap, … (spec 010)
//! ever-one openapi                 print the OpenAPI document
//! ever-one plugins                 list the plugins this build contains
//! ever-one platform dev-ca|openapi|tailscale-policy  dev CA, API documents, tailnet policy (spec 014/015)
//! ever-one provision <action>      the operator CLI over the Provisioner API (spec 015)
//! ever-one apps validate|render|schema  app manifests and their GitOps render (spec 021)
//! ever-one call [ACTION [JSON]]    list or invoke actions on a running platform ($ONE_URL, $ONE_API_KEY)
//! ever-one programs <action>       list, show, signal or cancel durable programs ($ONE_URL, $ONE_API_KEY)
//! ever-one env list|create|delete  a project's environments (spec 022), as `call` does
//! ever-one resources <action>      a project's resources (spec 022), as `call` does
//! ever-one releases list|get       a resource's immutable releases (spec 022), as `call` does
//! ever-one connect                 serve a BYO / managed server's jobs ($ONE_AGENT_URL, $ONE_AGENT_TOKEN)
//! ever-one loadtest [--scale S]    seed a scratch database and check the p99 budgets (spec 007)
//!   [--db-roles split|isolated]    … with per-plugin database roles (spec 010)
//! ```

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod access_cli;
mod accounts_cli;
mod actions;
mod app;
mod app_author;
mod app_dev;
mod app_link;
mod app_release;
mod apps;
mod build_cli;
mod builds_cli;
mod composition;
mod config;
mod db_roles;
mod deploy_dir;
mod deploy_flow_cli;
mod deployments_cli;
mod discovery_cli;
#[cfg(test)]
mod e2e;
mod fanout;
mod housekeeping;
mod jobs_cli;
mod kubernetes_cli;
#[cfg(all(test, feature = "live"))]
mod live;
mod loadtest;
mod metrics;
mod notifications_cli;
mod openapi;
mod platform;
mod previews_cli;
mod programs;
mod provision;
mod realtime;
mod replica;
mod reseal;
mod resources_cli;
mod security;
mod sources_cli;
mod spa;
mod static_serve;
mod targets_cli;
mod vars_cli;
mod worker;

use std::io::Write as _;

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::config::Config;

#[derive(Debug, Parser)]
#[command(
    name = "ever-one",
    version,
    about = "Ever One — the hosted platform for Ever Zero apps"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the API, the web app and the real-time endpoints.
    Serve {
        /// Also run the worker loops in this process (self-hosting convenience).
        #[arg(long, env = "ONE_WITH_WORKER")]
        with_worker: bool,
    },
    /// Run the outbox dispatcher, the job queue and the schedules.
    Worker,
    /// Apply every migration and exit. With `ONE_DB_ROLES` set, as the migrator
    /// (`ONE_DB_MIGRATE_URL`): roles and grants are reconciled first, and each schema's
    /// migrations run as its owner role.
    Migrate {
        /// Role modes: set every login's password again from `ONE_DB_ROLE_KEY` (rotation), then
        /// restart every process.
        #[arg(long)]
        rotate_passwords: bool,
        /// Role modes: print what roles and grants would change, migrate nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Per-plugin database roles (spec 010): see `ever-one db-roles --help`.
    DbRoles {
        #[command(subcommand)]
        action: db_roles::Action,
    },
    /// Print the `OpenAPI` document as JSON.
    Openapi,
    /// List the plugins this build contains.
    Plugins,
    /// Run one job as a runner agent (inside a runner container/process): reads `ONE_RUNNER_*`.
    Runner,
    /// Run a hosted site (inside its container): fetch its render, unpack it, start it.
    Site,
    /// Serve a folder of built files: the `ever-one-static` image's entrypoint for `static`
    /// builds. Reads `EVER_STATIC_DIR` (default `/srv`), `PORT` (8080), `EVER_STATIC_NOT_FOUND`
    /// (`spa` or `page`) and `EVER_STATIC_IMMUTABLE`.
    Static,
    /// One build in its client container on a server (spec 032 decision 5): the
    /// `ever-one-builder` image's entrypoint, started by the node's agent. Reads `EVER_BUILD_JOB`
    /// and `BUILDKIT_HOST` and prints the build's events as JSON lines; `build-step prune <scope>`
    /// frees `BuildKit`'s cache. Exit codes: 0 the outcome is printed, 1 a prune failed, 2 no job.
    #[command(hide = true)]
    BuildStep {
        /// `prune <scope>`, or nothing.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Serve a BYO / managed server's jobs: reads `ONE_AGENT_URL` and `ONE_AGENT_TOKEN`.
    Connect,
    /// Durable programs (spec 023) on a running platform, as the API key's account: list, get,
    /// events, signal, cancel. Reads `ONE_URL` and `ONE_API_KEY`. Exit codes: 0 done, 1 refused.
    Programs {
        #[command(subcommand)]
        action: programs::Action,
    },
    /// List (no action) or invoke an action on a running platform, as the API key's account:
    /// reads `ONE_URL` and `ONE_API_KEY` (the same registry the UI, assistant and MCP use).
    Call {
        /// The action (`teams.rename`); omit to list what the key may do.
        action: Option<String>,
        /// The input as JSON (`{"name":"Acme"}`).
        input: Option<String>,
    },
    /// A project's environments on a running platform (spec 022): reads `ONE_URL` and
    /// `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Env {
        #[command(subcommand)]
        action: resources_cli::EnvAction,
    },
    /// A project's resources on a running platform (spec 022): reads `ONE_URL` and
    /// `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Resources {
        #[command(subcommand)]
        action: resources_cli::ResourcesAction,
    },
    /// A resource's releases on a running platform (spec 022): reads `ONE_URL` and `ONE_API_KEY`,
    /// like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Releases {
        #[command(subcommand)]
        action: resources_cli::ReleasesAction,
    },
    /// Variables of a workspace, project, environment or resource on a running platform (spec
    /// 030): reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an
    /// error.
    Vars {
        #[command(subcommand)]
        action: vars_cli::VarsAction,
    },
    /// A team's notification channels and rules on a running platform (spec 038): reads
    /// `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Notifications {
        #[command(subcommand)]
        action: notifications_cli::NotificationsAction,
    },
    /// External secret managers bound to the workspace on a running platform (spec 030): reads
    /// `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Secrets {
        #[command(subcommand)]
        action: vars_cli::SecretsAction,
    },
    /// The workspace's Git connections and resource sources on a running platform (spec 029):
    /// reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Sources {
        #[command(subcommand)]
        action: sources_cli::SourcesAction,
    },
    /// Deploy a repository, a resource or a folder. `deploy <repository>` (spec 083): a Git
    /// repository or an image reference to a running app: detects it, prints the plan, creates
    /// the flow once confirmed (`--yes`, or asked on a terminal) and follows it; `--plan` creates
    /// nothing. `deploy res_…` (or `--resource`; spec 031): the resource through its pipeline, its
    /// head or `--commit`, `--image` or `--release`; `--wait` / `--follow` until it ends; with
    /// `--project` alone, a Zero project. `--dir` (spec 029): a folder to a resource without a Git
    /// host, packed with its `.gitignore`, `.everignore` and `.dockerignore` rules (never `.git/`,
    /// `.env`, `.env.*` unless `--include-dotenv`), uploaded and made the resource's source.
    /// Reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes of a resource or a folder: 0
    /// done, 1 refused (with `--wait`, it did not end ready), 2 an error. A repository's are
    /// listed at the end of `--help`: 1 always means nothing was created by the run, 2 that a
    /// flow exists, or may, and did not end deployed. A plan that deploys nothing (no builder
    /// here, say) is refused under `--yes` (1) unless `--allow-no-deploy`, and such a flow ends
    /// `created    nothing deployed: <reason>` (`--json`: `"deployed": false`).
    Deploy(Box<deploy_flow_cli::DeployArgs>),
    /// Roll a resource back to an earlier release (spec 031 decision 17): the one that served
    /// before by default. Exit codes: 0 done, 1 refused, 2 an error.
    Rollback(deployments_cli::RollbackArgs),
    /// Promote a resource's release into the same-named resource of another environment (spec
    /// 031 decision 19). Exit codes: 0 done, 1 refused, 2 an error.
    Promote(deployments_cli::PromoteArgs),
    /// Restart a resource: its current release again, every replica replaced (no build).
    Restart(deployments_cli::LifecycleArgs),
    /// Stop a resource: every process to 0 replicas; its release and routes stay.
    Stop(deployments_cli::LifecycleArgs),
    /// Start a stopped resource at its own replicas again.
    Start(deployments_cli::LifecycleArgs),
    /// Deployments on a running platform (spec 031): list, get, logs, cancel, approve, reject,
    /// release-lock. Reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1
    /// refused, 2 an error.
    Deployments {
        #[command(subcommand)]
        action: deployments_cli::DeploymentsAction,
    },
    /// A project's deploy hooks (spec 031 decision 7): create, list, revoke, rotate. Reads
    /// `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Hooks {
        #[command(subcommand)]
        action: deployments_cli::HooksAction,
    },
    /// Access control on a running platform (spec 044): `check` explains a decision; role
    /// bindings, groups, service accounts and their deploy tokens. Reads `ONE_URL` and
    /// `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error (`check`: 0 allowed,
    /// 1 not).
    Access {
        #[command(subcommand)]
        action: access_cli::AccessAction,
    },
    /// The team's audit log on a running platform (spec 044): `list` a page at a time, `export`
    /// as JSON lines or CSV. Reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done,
    /// 1 refused, 2 an error.
    Audit {
        #[command(subcommand)]
        action: access_cli::AuditAction,
    },
    /// Approval requests and environments' rules on a running platform (spec 044): list, get,
    /// approve, reject, cancel, override; `rules get|set|delete|override`. Reads `ONE_URL` and
    /// `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Approvals {
        #[command(subcommand)]
        action: access_cli::ApprovalsAction,
    },
    /// Where the workspace's things can run, on a running platform (spec 024): its own targets
    /// and the platform targets offered to it. Reads `ONE_URL` and `ONE_API_KEY`, like `call`.
    /// Exit codes: 0 done, 1 refused, 2 an error.
    Targets {
        #[command(subcommand)]
        action: targets_cli::TargetsAction,
    },
    /// A project's preview environments on a running platform (spec 033): list, create, destroy,
    /// approve, wake, extend, and the settings. Reads `ONE_URL` and `ONE_API_KEY`, like `call`.
    /// Exit codes: 0 done, 1 refused, 2 an error.
    Previews {
        #[command(subcommand)]
        action: previews_cli::PreviewsAction,
    },
    /// The workspace's attached Kubernetes clusters on a running platform (spec 028): attach,
    /// validate, the RBAC to apply. Reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes:
    /// 0 done, 1 refused, 2 an error.
    Kubernetes {
        #[command(subcommand)]
        action: kubernetes_cli::KubernetesAction,
    },
    /// What already runs at the workspace's places, on a running platform (spec 080): list the
    /// places, scan one (`discover <kind>/<id>`, read-only at the place), read what scans found
    /// (`items`, `item`, `scans`, `scan`). Reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit
    /// codes: 0 done, 1 refused, 2 an error.
    Discover(discovery_cli::DiscoverArgs),
    /// Adopt found items in place (spec 080): shows the plan, asks, adopts; nothing changes where
    /// they run. `--yes` skips the question. Exit codes: 0 done, 1 refused or not confirmed, 2
    /// an error.
    Adopt(discovery_cli::AdoptArgs),
    /// The workspace's adoptions (spec 080), active or `--released`.
    Adoptions(discovery_cli::AdoptionsArgs),
    /// Release an adoption (spec 080): nothing where the item runs changes; its history stays.
    /// `--yes` skips the question.
    Release(discovery_cli::ReleaseArgs),
    /// Operate an adopted item where it runs (spec 080): `status` and `logs` read; `start`,
    /// `stop`, `restart` and `reload` change what runs and ask first unless `--yes`. Exit codes:
    /// 0 done, 1 refused or not confirmed, 2 an error.
    Adopted(discovery_cli::AdoptedArgs),
    /// Connected accounts on a running platform (spec 081): the providers, the workspace's
    /// connections (list, get, verify, scan, disconnect), connecting one (a secret field from
    /// standard input only, piped) and adopting a server found in one. Reads `ONE_URL` and
    /// `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused or not confirmed, 2 an error
    /// (`adopt`: also an adoption that ended without joining).
    Accounts {
        #[command(subcommand)]
        action: accounts_cli::AccountsAction,
    },
    /// Import a project from a connected account or a platform's project file (spec 081):
    /// `import project <dsi_…|FILE|aim_…>` plans it, shows the plan, asks, applies it through the
    /// Git deploy flow and follows it; nothing at the source changes. Reads `ONE_URL` and
    /// `ONE_API_KEY`. Exit codes: 0 applied, 1 nothing was applied by this run, 2 the command line
    /// was refused, or the apply was sent and did not end applied.
    Import {
        #[command(subcommand)]
        action: accounts_cli::ImportAction,
    },
    /// Builds (spec 032): `build <resource> [--no-cache]` starts a build on a running platform
    /// (`ONE_URL`, `ONE_API_KEY`); `build detect [dir]` and `build eject` read a folder of this
    /// machine, offline. Exit codes: 0 done, 1 refused, 2 an error.
    #[command(args_conflicts_with_subcommands = true)]
    Build {
        #[command(subcommand)]
        action: Option<build_cli::BuildAction>,
        /// A resource (`res_…`) to build on the platform, at its source's current commit.
        resource: Option<String>,
        /// Build without the cache (and without reusing an identical build).
        #[arg(long)]
        no_cache: bool,
    },
    /// The workspace's builds on a running platform (spec 032): list, logs, cancel. Reads
    /// `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes: 0 done, 1 refused, 2 an error.
    Builds {
        #[command(subcommand)]
        action: builds_cli::BuildsAction,
    },
    /// The workspace's image registries on a running platform (spec 032): add, list, the local
    /// Docker's login to the built-in registry, a repository's tags. Reads `ONE_URL` and
    /// `ONE_API_KEY`. Exit codes: 0 done, 1 refused, 2 an error.
    Registry {
        #[command(subcommand)]
        action: builds_cli::RegistryAction,
    },
    /// Runs a command once in a resource's current release on the platform (spec 040): waits for
    /// it, prints the last lines of its output and exits with its code (`--detach`: prints the
    /// run's id). Reads `ONE_URL` and `ONE_API_KEY`.
    Run {
        /// The resource (`res_…`).
        resource: String,
        /// The process whose image and configuration it uses (default: the first).
        #[arg(long)]
        process: Option<String>,
        /// Seconds it may take (an hour by default).
        #[arg(long)]
        timeout: Option<u32>,
        /// Start it and print its id; do not wait.
        #[arg(long)]
        detach: bool,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// The workspace's runs on a running platform (spec 040): list, show, cancel. Reads
    /// `ONE_URL` and `ONE_API_KEY`. Exit codes: 0 done, 1 refused, 2 an error.
    Jobs {
        #[command(subcommand)]
        action: jobs_cli::JobsAction,
    },
    /// The workspace's placement policy on a running platform (spec 024): which targets its
    /// resources may be placed on. Reads `ONE_URL` and `ONE_API_KEY`, like `call`. Exit codes:
    /// 0 done, 1 refused, 2 an error.
    PlacementPolicy {
        #[command(subcommand)]
        action: targets_cli::PlacementPolicyAction,
    },
    /// Seed a scratch database (loopback `ONE_PUBLIC_URL` only) and check the p99 budgets.
    Loadtest {
        /// Corpus and rate multiplier: 1 is the reference load, CI runs 0.05.
        #[arg(long, default_value_t = 1.0)]
        scale: f64,
        /// Seconds each rate-driven scenario runs.
        #[arg(long, default_value_t = 30)]
        seconds: u64,
        /// Run with per-plugin database roles (`split` or `isolated`), in a scratch database
        /// with its own role prefix; the report adds the peak connections per domain.
        #[arg(long)]
        db_roles: Option<String>,
    },
    /// Re-seal every sealed value under the first key of `ONE_SEAL_KEYS`, so older keys can be
    /// retired. Prints a JSON report on stdout. Exits 2 while anything is left under another
    /// key (unreadable, changed meanwhile, a table that could not be read, or, in a dry run,
    /// anything still to re-seal).
    Reseal {
        /// The key to re-seal under: it must be the first in `ONE_SEAL_KEYS`, which every
        /// process must already run with.
        #[arg(long)]
        to: String,
        /// Count what would change, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// The Ever One platform API (spec 014): `dev-ca` writes a development CA and certificates for
    /// the platform listener; `openapi` prints a platform API document.
    Platform {
        #[command(subcommand)]
        action: platform::Action,
    },
    /// The operator CLI over the Provisioner API (spec 015 decision 24): create, read, stop,
    /// start and destroy agent machines as a registered caller (`ever-one-ops`), and verify a
    /// target in-process. Exit codes: 0 done, 2 refused, 3 backend error, 4 timeout.
    Provision {
        #[command(flatten)]
        connection: provision::Connection,
        #[command(subcommand)]
        action: provision::Action,
    },
    /// Print offline instructions for a coding agent without running the agent.
    Prompt {
        #[command(subcommand)]
        action: app_author::Prompt,
    },
    /// Create, check and package an App from a shared .works/works.yml document.
    App {
        #[command(subcommand)]
        action: app_author::Action,
    },
    /// Install a signed App directly from a GitHub release.
    Install(Box<app_release::Install>),
    /// Run static files or a prebuilt worker behind the One gateway and reload on save.
    Dev(app_dev::Dev),
    /// Link a static App folder to an existing One upload resource.
    Link(app_link::Link),
    /// Check the linked resource, target placement and last release of this App.
    Status(app_link::Status),
    /// Ever One Apps (spec 021): check app manifests (`ever-app.json`) and render an app into the
    /// `fleet-v1` repository layout. No database. Exit codes: 0 done, 1 a problem, 2 an error.
    Apps {
        #[command(subcommand)]
        action: apps::Action,
    },
    /// Print a fresh `ONE_SEAL_KEYS` entry (`kid:base64`) for sealing secrets at rest.
    Keygen {
        /// Key id (bump it when rotating: `k2`, `k3`, …; list the new key first).
        #[arg(default_value = "k1")]
        kid: String,
    },
}

/// The stack of the thread the program runs on.
const MAIN_STACK: usize = 16 * 1024 * 1024;

/// Runs [`run`] on a thread with a [`MAIN_STACK`] stack.
///
/// `run`'s future holds one arm per subcommand, and in a debug build it outgrew the 1 MiB stack
/// Windows gives a process's main thread: the binary overflowed before it could print `--help`.
/// The future is boxed and polled on a thread of our own with a large stack, on every platform,
/// so a debug build starts the same way a release build does.
fn main() -> anyhow::Result<()> {
    let program = std::thread::Builder::new()
        .name("main".into())
        .stack_size(MAIN_STACK)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(Box::pin(run()))
        })?;
    // A panic keeps its message and its exit code, as it would on the main thread.
    program
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[allow(clippy::too_many_lines, reason = "one arm per subcommand")]
async fn run() -> anyhow::Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // `ever-one deploy`'s refusal names no argument given: a mis-split `--var NAME value` would
        // show the value. Help and others print as clap prints them.
        Err(e) if e.use_stderr() && std::env::args_os().nth(1).is_some_and(|a| a == "deploy") => {
            writeln!(std::io::stderr(), "{}", deploy_flow_cli::usage_error(&e))?;
            std::process::exit(e.exit_code());
        }
        // Nor does `ever-one accounts|import`'s: a mis-split `--field NAME value` or `--var NAME
        // value` would show the value (spec 081).
        Err(e)
            if e.use_stderr()
                && std::env::args_os()
                    .nth(1)
                    .is_some_and(|a| a == "accounts" || a == "import") =>
        {
            let command = std::env::args_os()
                .nth(1)
                .and_then(|a| a.into_string().ok())
                .unwrap_or_default();
            writeln!(
                std::io::stderr(),
                "{}",
                accounts_cli::usage_error(&e, &command)
            )?;
            std::process::exit(e.exit_code());
        }
        Err(e)
            if e.use_stderr()
                && std::env::args_os()
                    .nth(1)
                    .is_some_and(|a| a == "install" || a == "app" || a == "prompt") =>
        {
            writeln!(
                std::io::stderr(),
                "Invalid app arguments. See 'ever one app --help', 'ever one install --help' or 'ever one prompt --help'."
            )?;
            std::process::exit(e.exit_code());
        }
        Err(e) => e.exit(),
    };
    // A command whose stdout is a report keeps the logs on stderr.
    init_tracing(matches!(
        cli.command,
        Command::Reseal { .. }
            | Command::BuildStep { .. }
            | Command::DbRoles { .. }
            | Command::Platform { .. }
            | Command::Provision { .. }
            | Command::Prompt { .. }
            | Command::App { .. }
            | Command::Link(_)
            | Command::Status(_)
            | Command::Dev(_)
            | Command::Install(_)
            | Command::Apps { .. }
            | Command::Env { .. }
            | Command::Resources { .. }
            | Command::Releases { .. }
            | Command::Vars { .. }
            | Command::Notifications { .. }
            | Command::Secrets { .. }
            | Command::Sources { .. }
            | Command::Deploy(_)
            | Command::Rollback(_)
            | Command::Promote(_)
            | Command::Restart(_)
            | Command::Stop(_)
            | Command::Start(_)
            | Command::Deployments { .. }
            | Command::Hooks { .. }
            | Command::Kubernetes { .. }
            | Command::Discover(_)
            | Command::Adopt(_)
            | Command::Adoptions(_)
            | Command::Release(_)
            | Command::Adopted(_)
            | Command::Accounts { .. }
            | Command::Import { .. }
            | Command::Targets { .. }
            | Command::Previews { .. }
            | Command::Access { .. }
            | Command::Audit { .. }
            | Command::Approvals { .. }
            | Command::PlacementPolicy { .. }
            | Command::Build { .. }
            | Command::Builds { .. }
            | Command::Registry { .. }
            | Command::Run { .. }
            | Command::Jobs { .. }
    ));
    // `ever-one platform …` needs no database or platform configuration (spec 014).
    if let Command::Platform { action } = cli.command {
        let text = platform::command(action)?;
        writeln!(std::io::stdout(), "{text}")?;
        return Ok(());
    }
    if let Command::Prompt { action } = cli.command {
        return action.print();
    }
    if let Command::App { action } = cli.command {
        std::process::exit(app_author::command(action).await);
    }
    if let Command::Link(args) = cli.command {
        std::process::exit(app_link::link(args).await);
    }
    if let Command::Status(args) = cli.command {
        std::process::exit(app_link::status(args).await);
    }
    if let Command::Dev(args) = cli.command {
        std::process::exit(app_dev::command(args).await);
    }
    if let Command::Install(args) = cli.command {
        std::process::exit(Box::pin(app_release::command(*args)).await);
    }
    // `ever-one apps …` reads and writes files only: no database (spec 021).
    if let Command::Apps { action } = cli.command {
        let outcome = match apps::command(action) {
            Ok(outcome) => outcome,
            Err(error) => {
                writeln!(std::io::stderr(), "ever-one apps: {error:#}")?;
                std::process::exit(apps::EXIT_ERROR);
            }
        };
        if !outcome.stdout.is_empty() {
            writeln!(std::io::stdout(), "{}", outcome.stdout.trim_end())?;
        }
        if !outcome.stderr.is_empty() {
            write!(std::io::stderr(), "{}", outcome.stderr)?;
        }
        std::process::exit(outcome.code);
    }
    // `ever-one provision …` talks to the Provisioner API: no database (spec 015).
    if let Command::Provision { connection, action } = cli.command {
        let outcome = match provision::run(&connection, action).await {
            Ok(outcome) => outcome,
            Err(error) => {
                writeln!(std::io::stderr(), "ever-one provision: {error:#}")?;
                std::process::exit(provision::EXIT_REFUSED);
            }
        };
        if !outcome.stdout.is_empty() {
            writeln!(std::io::stdout(), "{}", outcome.stdout)?;
        }
        if !outcome.stderr.is_empty() {
            write!(std::io::stderr(), "{}", outcome.stderr)?;
        }
        std::process::exit(outcome.code);
    }
    // `ever-one env|resources …` talk to a running platform as `call` does (spec 022).
    if let Command::Env { action } = cli.command {
        std::process::exit(resources_cli::env(action).await);
    }
    if let Command::Resources { action } = cli.command {
        std::process::exit(resources_cli::resources(action).await);
    }
    if let Command::Vars { action } = cli.command {
        std::process::exit(vars_cli::vars(action).await);
    }
    if let Command::Secrets { action } = cli.command {
        std::process::exit(vars_cli::secrets(action).await);
    }
    if let Command::Notifications { action } = cli.command {
        std::process::exit(notifications_cli::notifications(action).await);
    }
    if let Command::Releases { action } = cli.command {
        std::process::exit(resources_cli::releases(action).await);
    }
    if let Command::Sources { action } = cli.command {
        std::process::exit(sources_cli::sources(action).await);
    }
    // `ever-one deploy <repository>` (spec 083 / H62), `deploy res_…` (spec 031) or `deploy --dir`
    // (spec 029): one command, routed by what it is given.
    if let Command::Deploy(args) = cli.command {
        std::process::exit(deploy_flow_cli::command(*args).await);
    }
    // `ever-one rollback|promote|restart|stop|start|deployments|hooks` (spec 031 / H10).
    match cli.command {
        Command::Rollback(args) => std::process::exit(deployments_cli::rollback(args).await),
        Command::Promote(args) => std::process::exit(deployments_cli::promote(args).await),
        Command::Restart(args) => {
            std::process::exit(deployments_cli::lifecycle("deployments.restart", args).await)
        }
        Command::Stop(args) => {
            std::process::exit(deployments_cli::lifecycle("deployments.stop", args).await)
        }
        Command::Start(args) => {
            std::process::exit(deployments_cli::lifecycle("deployments.start", args).await)
        }
        Command::Deployments { action } => {
            std::process::exit(deployments_cli::deployments(action).await)
        }
        Command::Hooks { action } => std::process::exit(deployments_cli::hooks(action).await),
        _ => {}
    }
    // `ever-one build detect|eject` reads a local folder only; `build <resource>`, `builds` and
    // `registry` ask a running platform (spec 032 / H11).
    if let Command::Build {
        action,
        resource,
        no_cache,
    } = cli.command
    {
        std::process::exit(match (action, resource) {
            (Some(action), _) => build_cli::build(action).await,
            (None, Some(resource)) => builds_cli::start(&resource, no_cache).await,
            (None, None) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "error: name a resource to build, or `detect` / `eject`"
                );
                resources_cli::EXIT_ERROR
            }
        });
    }
    if let Command::Builds { action } = cli.command {
        std::process::exit(builds_cli::builds(action).await);
    }
    if let Command::Registry { action } = cli.command {
        std::process::exit(builds_cli::registry(action).await);
    }
    if let Command::Run {
        resource,
        process,
        timeout,
        detach,
        command,
    } = cli.command
    {
        std::process::exit(
            jobs_cli::run(jobs_cli::RunArgs {
                resource,
                process,
                timeout,
                detach,
                command,
            })
            .await,
        );
    }
    if let Command::Jobs { action } = cli.command {
        std::process::exit(jobs_cli::jobs(action).await);
    }
    if let Command::Kubernetes { action } = cli.command {
        std::process::exit(kubernetes_cli::kubernetes(action).await);
    }
    // `ever-one discover|adopt|adoptions|release` (spec 080 / H59).
    match cli.command {
        Command::Discover(args) => std::process::exit(discovery_cli::discover(args).await),
        Command::Adopt(args) => std::process::exit(discovery_cli::adopt(args).await),
        Command::Adoptions(args) => std::process::exit(discovery_cli::adoptions(args).await),
        Command::Release(args) => std::process::exit(discovery_cli::release(args).await),
        Command::Adopted(args) => std::process::exit(discovery_cli::adopted(args).await),
        _ => {}
    }
    // `ever-one accounts|import` (spec 081 / H60).
    match cli.command {
        Command::Accounts { action } => std::process::exit(accounts_cli::accounts(action).await),
        Command::Import { action } => std::process::exit(accounts_cli::import(action).await),
        _ => {}
    }
    if let Command::Previews { action } = cli.command {
        std::process::exit(previews_cli::previews(action).await);
    }
    if let Command::Access { action } = cli.command {
        std::process::exit(access_cli::access(action).await);
    }
    if let Command::Audit { action } = cli.command {
        std::process::exit(access_cli::audit(action).await);
    }
    if let Command::Approvals { action } = cli.command {
        std::process::exit(access_cli::approvals(action).await);
    }
    if let Command::Targets { action } = cli.command {
        std::process::exit(targets_cli::targets(action).await);
    }
    if let Command::PlacementPolicy { action } = cli.command {
        std::process::exit(targets_cli::placement_policy(action).await);
    }
    // Commands that run inside a runner or site container need no platform configuration.
    match &cli.command {
        Command::Runner => {
            let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
            let cfg = ever_one_runner_agent::AgentConfig::from_env(&env)
                .context("runner configuration")?;
            // Boxed: a console job's future (PTY, relay and push-back together) is large.
            let code = Box::pin(ever_one_runner_agent::run(cfg))
                .await
                .context("runner")?;
            std::process::exit(code);
        }
        Command::Site => {
            let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
            let code = ever_one_runner_agent::site::run(&env)
                .await
                .context("site")?;
            std::process::exit(code);
        }
        Command::Static => {
            let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
            std::process::exit(static_serve::run(&env).await);
        }
        Command::BuildStep { args } => {
            std::process::exit(ever_one_build_step::command(args).await);
        }
        Command::Call { action, input } => {
            let code = call(action.as_deref(), input.as_deref()).await?;
            std::process::exit(code);
        }
        Command::Programs { action } => {
            let code = programs::command(action).await?;
            std::process::exit(code);
        }

        Command::Connect => {
            let env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
            #[allow(
                unused_mut,
                reason = "unchanged when the build carries no probe family"
            )]
            let mut cfg = ever_one_runner_agent::connect::ConnectConfig::from_env(&env)
                .context("agent configuration")?;
            // What the host's owner allows of adopted things and where their files are kept
            // (spec 080 / H59), read once: for what every scan offers and for `adopted.*`.
            #[cfg(feature = "agent-adopted")]
            let adopted = ever_one_runner_agent::adopted::Settings::from_env(
                &env,
                cfg.state_dir.as_deref(),
                &ever_one_discovery_scan::host_from_env(&env).root,
            );
            // One may ask what already runs here: `inventory.scan`, read-only (spec 080 / H59).
            #[cfg(feature = "agent-discovery")]
            {
                let scanner: std::sync::Arc<dyn ever_one_discovery_api::Scanner> =
                    std::sync::Arc::new(ever_one_discovery_scan::StandardScanner::new(
                        ever_one_discovery_scan::standard(),
                        ever_one_discovery_scan::host_from_env(&env),
                    ));
                // Every scan says what this node carries out in place, so One offers nothing else:
                // what the host's owner allows of the `adopted.*` commands built in; nothing in a
                // build without them.
                #[cfg(feature = "agent-adopted")]
                let scanner = {
                    let host = ever_one_discovery_scan::host_from_env(&env);
                    ever_one_runner_agent::adopted::advertising(
                        scanner,
                        &ever_one_adopted::standard(&host.root, host.engine_socket.as_deref()),
                        &adopted,
                    )
                };
                cfg.handlers = std::mem::take(&mut cfg.handlers)
                    .merge(ever_one_runner_agent::inventory::handlers(scanner));
            }
            // One may read or operate what a person adopted, where it runs: `adopted.*`, only on
            // the objects of the alias map One sent, each one the node's scan found (spec 080 /
            // H59 decision 23). Off unless the host's owner sets `ONE_AGENT_ADOPTED`.
            #[cfg(feature = "agent-adopted")]
            {
                let host = ever_one_discovery_scan::host_from_env(&env);
                let scanner = std::sync::Arc::new(ever_one_discovery_scan::StandardScanner::new(
                    ever_one_discovery_scan::standard(),
                    host.clone(),
                ));
                cfg.handlers = std::mem::take(&mut cfg.handlers).merge(
                    ever_one_runner_agent::adopted::handlers(
                        ever_one_adopted::standard(&host.root, host.engine_socket.as_deref()),
                        scanner,
                        adopted,
                    ),
                );
            }
            // Jobs run as children with only their own environment; keep the token out of reach.
            ever_one_runner_agent::harden_process();
            let cancel = tokio_util::sync::CancellationToken::new();
            let stop = cancel.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                stop.cancel();
            });
            // What runs here is scanned again soon after it changed (spec 080): the engine's
            // events, through its socket (looked for at each attempt).
            #[cfg(feature = "agent-discovery")]
            if let Some(watch) =
                ever_one_discovery_scan::watch(&ever_one_discovery_scan::host_from_env(&env))
            {
                tokio::spawn(ever_one_runner_agent::changes::run(
                    watch,
                    cfg.outbox.clone(),
                    cancel.clone(),
                ));
            }
            ever_one_runner_agent::connect::connect(cfg, cancel)
                .await
                .context("connect")?;
            return Ok(());
        }
        _ => {}
    }
    let config = Config::from_env().context("configuration")?;

    match cli.command {
        Command::Serve { with_worker } => {
            // Runner children (and anything they start) run as this user: keep this process's
            // environment — database URL, seal keys, provider secrets — out of their reach.
            ever_one_runner_agent::harden_process();
            let served = app::serve(config, with_worker).await;
            flush_traces();
            served
        }
        Command::Worker => {
            ever_one_runner_agent::harden_process();
            let worked = worker::run_standalone(config).await;
            flush_traces();
            worked
        }
        Command::Migrate {
            rotate_passwords,
            dry_run,
        } => {
            if config.db_roles.mode == ever_one_db::roles::RoleMode::Off {
                anyhow::ensure!(
                    !rotate_passwords && !dry_run,
                    "--rotate-passwords and --dry-run need ONE_DB_ROLES (split or isolated)"
                );
                let pool = ever_one_db::connect(&config.database_url, 2)
                    .await
                    .context("connect to Postgres")?;
                composition::migrate(&pool).await?;
                tracing::info!("migrations applied");
                return Ok(());
            }
            let plan = db_roles::plan(&config.db_roles)?;
            db_roles::migrate(&config, &plan, rotate_passwords, dry_run).await?;
            tracing::info!(dry_run, "roles reconciled and migrations applied");
            Ok(())
        }
        Command::DbRoles { action } => db_roles::command(&config, action).await,
        Command::Openapi => {
            let doc = openapi::document(&composition::surfaces_without_state());
            let json = doc.to_pretty_json().context("serialise OpenAPI")?;
            std::io::stdout()
                .write_all(json.as_bytes())
                .context("write OpenAPI")?;
            Ok(())
        }
        Command::Reseal { to, dry_run } => reseal::command(&config, &to, dry_run).await,
        Command::Plugins => {
            let listing = composition::describe();
            std::io::stdout()
                .write_all(serde_json::to_string_pretty(&listing)?.as_bytes())
                .context("write listing")?;
            Ok(())
        }
        Command::Loadtest {
            scale,
            seconds,
            db_roles,
        } => {
            let db_roles = db_roles
                .as_deref()
                .map(ever_one_db::roles::RoleMode::parse)
                .transpose()?;
            let code = loadtest::run(
                config,
                loadtest::Options {
                    scale,
                    seconds,
                    db_roles,
                },
            )
            .await?;
            std::process::exit(code);
        }
        Command::Runner
        | Command::Site
        | Command::Static
        | Command::BuildStep { .. }
        | Command::Connect
        | Command::Call { .. }
        | Command::Programs { .. }
        | Command::Env { .. }
        | Command::Resources { .. }
        | Command::Releases { .. }
        | Command::Vars { .. }
        | Command::Notifications { .. }
        | Command::Secrets { .. }
        | Command::Sources { .. }
        | Command::Deploy(_)
        | Command::Rollback(_)
        | Command::Promote(_)
        | Command::Restart(_)
        | Command::Stop(_)
        | Command::Start(_)
        | Command::Deployments { .. }
        | Command::Hooks { .. }
        | Command::Kubernetes { .. }
        | Command::Discover(_)
        | Command::Adopt(_)
        | Command::Adoptions(_)
        | Command::Release(_)
        | Command::Adopted(_)
        | Command::Accounts { .. }
        | Command::Import { .. }
        | Command::Targets { .. }
        | Command::Previews { .. }
        | Command::Access { .. }
        | Command::Audit { .. }
        | Command::Approvals { .. }
        | Command::PlacementPolicy { .. }
        | Command::Platform { .. }
        | Command::Provision { .. }
        | Command::Prompt { .. }
        | Command::App { .. }
        | Command::Link(_)
        | Command::Status(_)
        | Command::Dev(_)
        | Command::Install(_)
        | Command::Apps { .. }
        | Command::Build { .. }
        | Command::Builds { .. }
        | Command::Registry { .. }
        | Command::Run { .. }
        | Command::Jobs { .. } => Ok(()),
        Command::Keygen { kid } => {
            let spec = ever_one_crypto::generate_key_spec(&kid).context("generate key")?;
            std::io::stdout()
                .write_all(
                    format!(
                        "{spec}
"
                    )
                    .as_bytes(),
                )
                .context("write key")?;
            Ok(())
        }
    }
}

/// Logs to stdout (`ONE_LOG_FORMAT=json` for JSON lines), plus OTLP traces when built with the
/// `otlp` feature and `OTEL_EXPORTER_OTLP_ENDPOINT` (or `…_TRACES_ENDPOINT`) is set.
fn init_tracing(to_stderr: bool) {
    use tracing_subscriber::fmt::writer::BoxMakeWriter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,ever_one=debug,sqlx=warn"));
    let json = std::env::var("ONE_LOG_FORMAT").is_ok_and(|v| v == "json");
    let writer = || {
        if to_stderr {
            BoxMakeWriter::new(std::io::stderr)
        } else {
            BoxMakeWriter::new(std::io::stdout)
        }
    };
    let (plain, structured) = if json {
        (
            None,
            Some(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_writer(writer()),
            ),
        )
    } else {
        (
            Some(tracing_subscriber::fmt::layer().with_writer(writer())),
            None,
        )
    };
    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(plain)
        .with(structured);
    #[cfg(feature = "otlp")]
    let registry = registry.with(otlp::layer());
    registry.init();
}

/// Sends spans still queued for export (a no-op without the `otlp` feature).
fn flush_traces() {
    #[cfg(feature = "otlp")]
    otlp::shutdown();
}

#[cfg(feature = "otlp")]
mod otlp {
    //! OTLP/HTTP trace export (NFR-008; spec 007 decision 3), configured by the standard
    //! `OTEL_*` variables.

    use std::io::Write as _;
    use std::sync::OnceLock;

    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::SdkTracerProvider;

    static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

    fn configured() -> bool {
        [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        ]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
    }

    /// The export layer, or `None` (nothing exported) when no endpoint is configured or the
    /// exporter cannot be built (logged; serving never depends on it).
    pub(crate) fn layer<S>() -> Option<impl tracing_subscriber::Layer<S>>
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        if !configured() {
            return None;
        }
        let exporter = match opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .build()
        {
            Ok(e) => e,
            Err(e) => {
                // Tracing is not up yet: say it where an operator looks.
                let _ = writeln!(std::io::stderr(), "ever-one: OTLP export disabled: {e}");
                return None;
            }
        };
        let service = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "ever-one".into());
        let provider = SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(
                opentelemetry_sdk::Resource::builder()
                    .with_service_name(service)
                    .build(),
            )
            .build();
        let tracer = provider.tracer("ever-one");
        let _ = PROVIDER.set(provider);
        Some(tracing_opentelemetry::layer().with_tracer(tracer))
    }

    /// Flushes queued spans (on exit).
    pub(crate) fn shutdown() {
        if let Some(p) = PROVIDER.get() {
            let _ = p.shutdown();
        }
    }
}

/// `ever-one call`: the operator CLI over `/v1/actions` (exit 0 on success, 1 on a refusal).
async fn call(action: Option<&str>, input: Option<&str>) -> anyhow::Result<i32> {
    let url = std::env::var("ONE_URL").context("ONE_URL is not set")?;
    let key = std::env::var("ONE_API_KEY").context("ONE_API_KEY is not set")?;
    let base = url.trim_end_matches('/');
    let http = reqwest::Client::new();
    let response = match action {
        None => http.get(format!("{base}/v1/actions")),
        Some(name) => {
            let input: serde_json::Value = match input {
                Some(text) => serde_json::from_str(text).context("the input is not JSON")?,
                None => serde_json::json!({}),
            };
            let name: String = name
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                        char::from(b).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            http.post(format!("{base}/v1/actions/{name}"))
                .json(&serde_json::json!({ "input": input }))
        }
    }
    .bearer_auth(key)
    .send()
    .await
    .context("reach the platform")?;
    let ok = response.status().is_success();
    let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    let text = serde_json::to_string_pretty(&body)?;
    if ok {
        writeln!(std::io::stdout(), "{text}")?;
        Ok(0)
    } else {
        writeln!(std::io::stderr(), "{text}")?;
        Ok(1)
    }
}

#[cfg(test)]
mod cli_tests {
    use clap::Parser as _;

    use super::{Cli, Command};

    /// Spec 040 decision 19: `run <resource> -- <command…>` keeps the command whole after `--`.
    #[test]
    fn run_takes_a_resource_and_the_command_after_the_separator() {
        let parsed = Cli::try_parse_from([
            "ever-one",
            "run",
            "res_web",
            "--process",
            "worker",
            "--timeout",
            "60",
            "--detach",
            "--",
            "./manage.py",
            "migrate",
            "--fake",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Command::Run { ref resource, ref process, timeout: Some(60), detach: true, ref command }
                if resource == "res_web"
                    && process.as_deref() == Some("worker")
                    && command == &["./manage.py", "migrate", "--fake"]
        ));
        assert!(
            Cli::try_parse_from(["ever-one", "run", "res_web"]).is_err(),
            "no command"
        );
        for args in [
            vec!["ever-one", "jobs", "runs", "--resource", "res_web"],
            vec!["ever-one", "jobs", "get", "jrn_1"],
            vec!["ever-one", "jobs", "cancel", "jrn_1"],
            vec!["ever-one", "jobs", "list", "--state", "failing", "--json"],
            vec!["ever-one", "jobs", "show", "job_1"],
            vec!["ever-one", "jobs", "trigger", "job_1"],
            vec!["ever-one", "jobs", "suspend", "job_1"],
            vec!["ever-one", "jobs", "resume", "job_1"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?}");
        }
    }

    /// Spec 032 decision 35: `build <resource>` asks the platform; `build detect|eject` stay
    /// local; `builds` and `registry` are their own commands.
    #[test]
    fn build_takes_a_resource_or_a_local_subcommand() {
        let parsed = Cli::try_parse_from(["ever-one", "build", "res_web", "--no-cache"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Build { action: None, resource: Some(ref r), no_cache: true } if r == "res_web"
        ));
        let parsed = Cli::try_parse_from(["ever-one", "build", "detect", "."]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Build {
                action: Some(_),
                resource: None,
                ..
            }
        ));
        for args in [
            vec!["ever-one", "builds", "list", "--resource", "res_web"],
            vec!["ever-one", "builds", "logs", "bld_1", "--follow"],
            vec!["ever-one", "builds", "cancel", "bld_1"],
            vec!["ever-one", "registry", "list"],
            vec!["ever-one", "registry", "login"],
            vec![
                "ever-one", "registry", "tags", "reg_1", "team/app", "--limit", "10",
            ],
            vec![
                "ever-one",
                "registry",
                "add",
                "--name",
                "gh",
                "--flavour",
                "ghcr",
                "--endpoint",
                "ghcr.io",
                "--username",
                "bot",
                "--password-stdin",
            ],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?}");
        }
    }
}
