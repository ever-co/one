//! `ever-one deploy <repository>` (spec 083 / H62 plan §9): a Git repository (or an image
//! reference) to a running app, from a terminal. It runs the same actions as REST, MCP and the
//! console, through the routes under `/v1/deploy-flow`; nothing here plans or creates by itself:
//!
//! 1. `POST /detect` (`surface: cli`), printed;
//! 2. `POST /plans` with the person's choices, printed: every operation, what is skipped and why (a
//!    variable left to the app's own default says how to set it: `--var NAME=…`), whether it
//!    deploys anything (`deploys nothing: <reason>`), the findings. `--plan` stops here (exit 0, or
//!    1 when blocked): detect and plan write nothing but the flow's own record;
//! 3. a blocker stops it (exit 1, the findings printed); without `--yes` it asks on a terminal and
//!    refuses elsewhere (exit 1). Under `--yes` a plan that deploys nothing is refused (exit 1)
//!    unless `--allow-no-deploy`;
//! 4. `POST /flows` with the plan's hash, the given values and an `Idempotency-Key` (`--key`, or a
//!    fresh ULID per invocation, reused by this command's own retries). A key that already made a
//!    flow (an earlier run with the same `--key`) answers that flow, the caller's own. It is
//!    followed only when the platform says it answers this same request (`same_request`); for
//!    another request the command refuses (exit 1), naming it and following nothing, and a same
//!    request's flow that already ended failed or canceled is named, not followed (exit 2);
//! 5. it prints the flow's id at once and follows `GET /flows/{id}` every 2 s, printing each step
//!    change: exit 0 with the address (or why there is none yet; a flow that deployed nothing
//!    ends `created    nothing deployed: <reason>`), 2 when the flow fails (the failed step and the
//!    diagnosis printed). When it stops following short of the end, it says the flow may still be
//!    running and how to read and cancel it (exit 2). `--no-wait` stops after the create (exit 0).
//!
//! Every way it ends is an [`Ending`], whose exit code is [`ENDINGS`]'s: the one list the help and
//! `docs/platform/deploy-from-git.md` say too. 1 is exactly "this run created nothing"; 2 "a flow
//! exists, or may, and did not end deployed or could not be followed", and a command line or an
//! environment refused, as every command of `ever-one`.
//!
//! `ever-one deploy` is one command for three things, routed by what it is given ([`mode`]):
//!
//! - a repository or an image reference: the deploy flow above (spec 083);
//! - a resource, `res_…` or `--resource` (or `--project` alone, a Zero project): spec 031's
//!   pipeline ([`crate::deployments_cli::deploy`]), unchanged;
//! - `--dir`: spec 029's deploy of a folder to an existing resource ([`crate::deploy_dir`]), which
//!   first prints what the detector makes of the folder, read through the detection's budget
//!   ([`detect_dir`]).
//!
//! A repository and `--dir` are one exclusive group, and each form's flags are refused with the
//! others: clap refuses what it can see, and [`mode`] what depends on whether the positional
//! argument is a resource (`res_…`).
//!
//! **Secrets.** The platform's address and key are read from `ONE_URL` and `ONE_API_KEY`, as every
//! platform command reads them (`call`, `env`, `resources`, `deploy --dir`); the key is never a
//! flag. `--key` is the create's idempotency key, not a credential. A value given with `--var
//! NAME=value`, or `NAME=-` (read from standard input, which must not be a terminal, where typing
//! it would show it; at most 64 KiB, and not read under `--plan`), and the `--key` go in the
//! create's body and header only: they are never printed, logged or put in an error, the
//! arguments' `Debug` shows names only, the platform's `Debug` its address without a user, a
//! password or a query, and the parser's own refusal repeats no argument ([`usage_error`]).

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal as _, Read as _, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use clap::ArgGroup;
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::resources_cli::{EXIT_ERROR, EXIT_OK, EXIT_REFUSED};

/// How often a running flow is read (plan §9).
const POLL: Duration = Duration::from_secs(2);
/// The longest the command follows a flow: past the create program's own hard deadline.
const FOLLOW_MAX: Duration = Duration::from_mins(125);
/// Attempts of one create, all with the same idempotency key.
const CREATE_ATTEMPTS: u32 = 3;
/// Reads of a running flow that may fail in a row before the command gives up.
const FOLLOW_FAILURES_MAX: u32 = 5;
/// The longest one request may take (a detection reads the Git host within 30 s).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// The longest idempotency key the platform accepts.
const KEY_MAX: usize = 255;
/// The longest variable name the platform accepts.
const NAME_MAX: usize = 128;
/// The longest value the platform accepts (the create's `values`).
const VALUE_MAX: usize = 65_536;
/// The most standard input read for a `NAME=-` value: the longest value, a line end (`\r\n`) and
/// one byte more, which tells a longer one.
const READ_MAX: u64 = VALUE_MAX as u64 + 3;

/// What a flag of the deploy flow is refused beside: a folder, a resource, and spec 031's flags.
const NOT_WITH_THE_FLOW: [&str; 11] = [
    "dir",
    "resource",
    "commit",
    "image",
    "release",
    "force_rebuild",
    "no_cache",
    "outside_window",
    "note",
    "wait",
    "follow",
];

/// Declares [`Ending`], each ending's exit code and meaning, and [`ENDINGS`] in one place: an
/// ending cannot exist without its code and its line in the list, and [`Ending::code`] is an
/// exhaustive match, so one missing from the list does not compile.
macro_rules! endings {
    ($( $(#[$doc:meta])* $ending:ident => $code:expr, $means:expr; )+) => {
        /// How `ever-one deploy <repository>` ends. Its exit code and what it means are in
        /// [`ENDINGS`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Ending {
            $( $(#[$doc])* $ending, )+
        }

        /// Every [`Ending`] with its exit code and what it means: the one list the command, its
        /// help ([`exit_codes_help`]) and `docs/platform/deploy-from-git.md` say (a test holds the
        /// three together). 1 is exactly "this run created nothing", so a script may run it again
        /// with a new key; 2 "a flow exists, or may, and did not end deployed or could not be
        /// followed to its end"; a command line or an environment the command refuses exits 2, as
        /// every `ever-one` command (clap's own refusal included).
        pub(crate) const ENDINGS: [(Ending, i32, &str); [$( stringify!($ending) ),+].len()] =
            [$( (Ending::$ending, $code, $means), )+];

        impl Ending {
            /// Its exit code: an exhaustive match, written with [`ENDINGS`].
            pub(crate) const fn code(self) -> i32 {
                match self {
                    $( Self::$ending => $code, )+
                }
            }
        }
    };
}

endings! {
    /// The flow deployed what its plan says.
    Deployed => EXIT_OK,
        "The flow deployed what its plan says: its address is printed, or why there is none yet.";
    /// A flow whose plan deploys nothing made its other objects.
    NothingDeployed => EXIT_OK,
        "A flow whose plan deploys nothing (confirmed on a terminal, or with `--allow-no-deploy`) made its other objects: `created    nothing deployed: <reason>`, and `--json` says `\"deployed\": false`.";
    /// `--plan` printed a plan that is not blocked.
    Planned => EXIT_OK,
        "`--plan` printed a plan that is not blocked; nothing was created.";
    /// `--no-wait`: the flow was created (or the key's, for this same request), not followed.
    Started => EXIT_OK,
        "`--no-wait`: the flow was created (or the `--key`'s flow for this same request was named) and is not followed.";
    /// A blocker stands.
    Blocked => EXIT_REFUSED,
        "A blocker stands (`--plan` too); the findings are printed.";
    /// Nobody confirmed.
    NotConfirmed => EXIT_REFUSED,
        "Nobody confirmed: no `--yes` and no terminal to ask on, or the answer was no.";
    /// Under `--yes`, a plan that deploys nothing, without `--allow-no-deploy`.
    DeploysNothing => EXIT_REFUSED,
        "Under `--yes`, a plan that deploys nothing, without `--allow-no-deploy`.";
    /// The plan changed since it was shown.
    PlanChanged => EXIT_REFUSED,
        "The plan changed since it was shown: run the command again to see the new one.";
    /// The key was used for another request.
    KeyUsedElsewhere => EXIT_REFUSED,
        "The `--key` was used for another request: the flow it made is named, never followed; use another `--key`.";
    /// The platform refused, or failed, before anything was created.
    Refused => EXIT_REFUSED,
        "The platform refused the detection, the plan or the create, or failed before the create.";
    /// The flow failed or was canceled, or the key's flow for this same request did.
    FlowFailed => EXIT_ERROR,
        "The flow failed or was canceled (the failed step and the diagnosis are printed), or the `--key` already made this same request's flow and it ended so: use another `--key` to try again.";
    /// Following stopped short of the end.
    NotFollowed => EXIT_ERROR,
        "Following stopped short of the end (refused, the platform not answering, or the time limit): the flow may still be running, and how to read and cancel it is printed.";
    /// A create attempt was not answered and no later one settled it: the flow may exist.
    CreateUnanswered => EXIT_ERROR,
        "A create attempt was not answered (no answer, or a 5xx) and no later attempt was accepted or named the `--key`'s flow: the flow may have been created, and how to read it is printed.";
    /// The command line or the environment was refused.
    Usage => EXIT_ERROR,
        "The command line or the environment was refused (a flag, a `--var` that is not `NAME=value`, `ONE_URL` or `ONE_API_KEY` not set).";
}

/// The exit codes `ever-one deploy --help` lists, from [`ENDINGS`].
pub(crate) fn exit_codes_help() -> String {
    use std::fmt::Write as _;
    let mut help = String::from(
        "Exit codes of `ever-one deploy <repository>` (1: this run created nothing, so it may run \
         again, with a new --key if it gave one; 2: a flow exists, or may, and did not end \
         deployed):",
    );
    for (_, code, means) in ENDINGS {
        let _ = write!(help, "\n  {code}  {means}");
    }
    help
}

/// `ever-one deploy`: a repository or an image through the deploy flow (spec 083), a resource
/// through its pipeline or a Zero project (spec 031), or a folder to an existing resource (spec
/// 029). Which one is [`mode`]'s answer.
#[derive(Clone, clap::Args)]
#[command(group(
    ArgGroup::new("what")
        .required(false)
        .multiple(true)
        .args(["repository", "dir", "resource", "project"])
))]
#[command(group(ArgGroup::new("app_destination").multiple(true).args(["target","server_group"])))]
#[command(after_long_help = exit_codes_help())]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one field per command-line switch"
)]
pub(crate) struct DeployArgs {
    /// Omit this argument in a linked static App folder to deploy the checked assets.
    /// The repository (`https://host/owner/name`, `host:owner/name`) or an image reference
    /// (`registry/name:tag`): detected, planned, created and followed (spec 083). Or a resource
    /// (`res_…`): deployed through its pipeline (spec 031), or with `--dir` given that folder.
    #[arg(value_name = "REPOSITORY|RESOURCE")]
    pub(crate) repository: Option<String>,
    /// A folder of this machine, deployed to an existing resource (`res_…` or `--resource`)
    /// without a Git host (spec 029): packed with its ignore rules and uploaded. What the
    /// detector makes of it is printed first.
    #[arg(long)]
    pub(crate) dir: Option<PathBuf>,
    /// The branch, tag or commit (default: the default branch): a repository's, or a Zero
    /// project's (with `--project` alone). A resource takes `--commit`.
    #[arg(long = "ref", value_name = "REF", conflicts_with = "dir")]
    pub(crate) git_ref: Option<String>,
    /// The directory to deploy, in a repository with several.
    #[arg(long, value_name = "DIR", conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) root: Option<String>,
    /// With a repository: an existing project's slug, or the name of a new one (default: the
    /// repository's name). Alone: a Zero project to build and serve (spec 031).
    #[arg(long, conflicts_with_all = ["dir", "resource"])]
    pub(crate) project: Option<String>,
    /// Create and link this public App folder on an existing project's development target.
    #[arg(long, requires = "app_destination", conflicts_with_all = ["project", "repository", "resource", "dir", "yes"])]
    pub(crate) app_project: Option<String>,
    /// Limit App placement to a One server group. Add --target if several nodes match.
    #[arg(long, requires = "app_project")]
    pub(crate) server_group: Option<String>,
    /// Confirm only a reviewed --app-project plan.
    #[arg(long, requires = "app_project", conflicts_with = "plan")]
    pub(crate) approve_plan: Option<String>,
    /// The environment (default production): a repository's, or a Zero project's.
    #[arg(long = "env", value_name = "ENV", conflicts_with = "dir")]
    pub(crate) environment: Option<String>,
    /// The resource's name (default: from the repository's name).
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) name: Option<String>,
    /// The target to place what the flow makes on (`tgt_…`; default: the environment's).
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) target: Option<String>,
    /// The port the app listens on, when you know it.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW, value_parser = clap::value_parser!(u16).range(1..))]
    pub(crate) port: Option<u16>,
    /// How to build it in place of what the detector chose: `dockerfile`, `detect` or `static`
    /// (one of the detection's builders). The kind, the commands and the port follow it.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW, value_parser = ["dockerfile", "detect", "static"])]
    pub(crate) builder: Option<String>,
    /// A variable's value: `NAME=value`, or `NAME=-` to read it from standard input (piped, at
    /// most 64 KiB, its line end dropped; not read with `--plan`). Give a secret as `NAME=-`: an
    /// argument shows in the process list and the shell's history. Also sets a variable the plan
    /// leaves to the app's own default. Never printed.
    #[arg(long = "var", value_name = "NAME=VALUE", conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) vars: Vec<String>,
    /// A variable the platform generates a value for, once.
    #[arg(long = "generate", value_name = "NAME", conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) generate: Vec<String>,
    /// `create` (default when the app wants one), `none`, or an existing database (`res_…`).
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) database: Option<String>,
    /// `generated` (default) or your own host name.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) domain: Option<String>,
    /// Do not deploy on every push.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) no_push: bool,
    /// Print the detection and the plan, create nothing: exit 0, or 1 when the plan is blocked
    /// (its blockers printed).
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) plan: bool,
    /// Create without asking. A plan that deploys nothing (an installation without a builder,
    /// say) is then refused (exit 1) before anything is made, unless `--allow-no-deploy`.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) yes: bool,
    /// Create the flow even when its plan deploys nothing: it makes the other objects, ends
    /// `created    nothing deployed: <reason>` and exits 0 (`--json`: `"deployed": false`).
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) allow_no_deploy: bool,
    /// The create's idempotency key (default: a new one for each run of the command). A key is
    /// yours alone and answers one flow, and a later run with it creates no other: a run of the
    /// same request follows the flow the key already made (or, with `--no-wait`, says how to read
    /// it; one that ended failed is named, exit 2); a run of another request is refused (exit 1)
    /// and follows nothing. Never printed.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) key: Option<String>,
    /// Do not follow the flow once it is created.
    #[arg(long, conflicts_with_all = NOT_WITH_THE_FLOW)]
    pub(crate) no_wait: bool,
    /// The resource (`res_…`), as a flag (the positional form is the same): deployed through its
    /// pipeline, or with `--dir` given that folder.
    #[arg(long, conflicts_with = "repository")]
    pub(crate) resource: Option<String>,
    /// A resource: the commit to build.
    #[arg(long, conflicts_with_all = ["dir", "image", "release", "project"])]
    pub(crate) commit: Option<String>,
    /// A resource: an image by digest or tag, no build.
    #[arg(long, conflicts_with_all = ["dir", "release", "project"])]
    pub(crate) image: Option<String>,
    /// A resource: an earlier release (`rel_…`) to deploy again.
    #[arg(long, conflicts_with_all = ["dir", "project"])]
    pub(crate) release: Option<String>,
    /// A resource: build again even when the commit was built before.
    #[arg(long, conflicts_with = "dir")]
    pub(crate) force_rebuild: bool,
    /// A resource: build without the build cache.
    #[arg(long, conflicts_with = "dir")]
    pub(crate) no_cache: bool,
    /// A resource or a Zero project: deploy outside the environment's deploy windows (audited).
    #[arg(long, conflicts_with = "dir")]
    pub(crate) outside_window: bool,
    /// A resource or a Zero project: a note kept on the deployment.
    #[arg(long, conflicts_with = "dir")]
    pub(crate) note: Option<String>,
    /// A resource or a Zero project: wait until the deployment ends; exit 0 only when it ends
    /// `ready`.
    #[arg(long, conflicts_with = "dir")]
    pub(crate) wait: bool,
    /// A resource or a Zero project: like `--wait`, printing each status and phase as it changes.
    #[arg(long, conflicts_with = "dir")]
    pub(crate) follow: bool,
    /// With `--dir`: pack `.env` and `.env.*` files too.
    #[arg(long, requires = "dir")]
    pub(crate) include_dotenv: bool,
    /// With `--dir`: switch a resource that builds from a Git repository or an image to this
    /// folder.
    #[arg(long, requires = "dir")]
    pub(crate) replace_source: bool,
    /// With `--dir`: pack and list the files, upload nothing.
    #[arg(long, requires = "dir")]
    pub(crate) dry_run: bool,
    /// Print JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// What `ever-one deploy` was asked to do.
#[derive(Debug)]
pub(crate) enum Mode {
    /// A v2 static App in the current folder.
    App,
    /// A repository or an image through the deploy flow (spec 083).
    Flow,
    /// A resource through its pipeline, or a Zero project (spec 031).
    Pipeline(crate::deployments_cli::DeployArgs),
    /// A folder to an existing resource (spec 029).
    Folder(crate::deploy_dir::Options),
}

/// Whether the positional argument names a resource: `res_` and letters or digits, as a resource's
/// id is. Anything else is a repository or an image reference (an image named like a resource is
/// written with its registry: `registry.example.com/library/res_x`).
fn is_resource(what: &str) -> bool {
    what.strip_prefix("res_")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The deploy flow's own flags that were given.
fn flow_flags(a: &DeployArgs) -> Vec<&'static str> {
    [
        (a.root.is_some(), "--root"),
        (a.name.is_some(), "--name"),
        (a.target.is_some(), "--target"),
        (a.port.is_some(), "--port"),
        (a.builder.is_some(), "--builder"),
        (!a.vars.is_empty(), "--var"),
        (!a.generate.is_empty(), "--generate"),
        (a.database.is_some(), "--database"),
        (a.domain.is_some(), "--domain"),
        (a.no_push, "--no-push"),
        (a.plan, "--plan"),
        (a.yes, "--yes"),
        (a.allow_no_deploy, "--allow-no-deploy"),
        (a.key.is_some(), "--key"),
        (a.no_wait, "--no-wait"),
    ]
    .into_iter()
    .filter_map(|(given, flag)| given.then_some(flag))
    .collect()
}

/// Spec 031's own flags (a resource's or a Zero project's deployment) that were given.
fn pipeline_flags(a: &DeployArgs) -> Vec<&'static str> {
    [
        (a.commit.is_some(), "--commit"),
        (a.image.is_some(), "--image"),
        (a.release.is_some(), "--release"),
        (a.force_rebuild, "--force-rebuild"),
        (a.no_cache, "--no-cache"),
        (a.outside_window, "--outside-window"),
        (a.note.is_some(), "--note"),
        (a.wait, "--wait"),
        (a.follow, "--follow"),
    ]
    .into_iter()
    .filter_map(|(given, flag)| given.then_some(flag))
    .collect()
}

/// Which deploy `args` asks for, or why none: clap refused what it could see, this refuses what
/// depends on whether the positional argument is a resource. A resource is never deployed through
/// the flow, nor a repository through a resource's pipeline.
///
/// # Errors
/// A form given another form's flags, or `--dir` without a resource.
pub(crate) fn mode(args: &DeployArgs) -> Result<Mode, String> {
    if let Some(dir) = &args.dir {
        let resource = match (&args.resource, &args.repository) {
            (Some(resource), _) => resource.clone(),
            (None, Some(what)) if is_resource(what) => what.clone(),
            (None, Some(_)) => {
                return Err(
                    "--dir deploys a folder to a resource (`res_…`); a repository is \
                            deployed without --dir"
                        .to_owned(),
                );
            }
            (None, None) => return Err("--dir needs the resource (`res_…`)".to_owned()),
        };
        return Ok(Mode::Folder(crate::deploy_dir::Options {
            dir: dir.clone(),
            resource,
            include_dotenv: args.include_dotenv,
            replace_source: args.replace_source,
            dry_run: args.dry_run,
            json: args.json,
        }));
    }
    let resource = match &args.repository {
        Some(what) if is_resource(what) => Some(what.clone()),
        Some(_) => {
            let pipeline = pipeline_flags(args);
            if !pipeline.is_empty() {
                return Err(format!(
                    "{} deploy a resource (`ever-one deploy res_…`), not a repository",
                    pipeline.join(", ")
                ));
            }
            return Ok(Mode::Flow);
        }
        None => args.resource.clone(),
    };
    if resource.is_none() && args.project.is_none() {
        let options_ok = pipeline_flags(args).is_empty()
            && args.git_ref.is_none()
            && args.environment.is_none()
            && flow_flags(args).iter().all(|name| {
                matches!(*name, "--plan" | "--yes")
                    || (*name == "--target" && args.app_project.is_some())
            });
        if options_ok && Path::new(".works/works.yml").is_file() {
            return Ok(Mode::App);
        }
        return Err("give a repository, project or resource, or run deploy [--plan] [--yes] [--json] in an App folder".to_owned());
    }
    let flow = flow_flags(args);
    if !flow.is_empty() {
        return Err(format!(
            "{} deploy a repository (`ever-one deploy <repository>`), not a resource or a Zero \
             project",
            flow.join(", ")
        ));
    }
    if resource.is_some() && args.project.is_some() {
        return Err(
            "--project is a Zero project's (alone) or a repository's project, not a \
                    resource's"
                .to_owned(),
        );
    }
    Ok(Mode::Pipeline(crate::deployments_cli::DeployArgs {
        resource,
        project: args.project.clone(),
        env: args.environment.clone(),
        git_ref: args.git_ref.clone(),
        commit: args.commit.clone(),
        image: args.image.clone(),
        release: args.release.clone(),
        force_rebuild: args.force_rebuild,
        no_cache: args.no_cache,
        outside_window: args.outside_window,
        note: args.note.clone(),
        wait: args.wait,
        follow: args.follow,
        json: args.json,
    }))
}

impl std::fmt::Debug for DeployArgs {
    /// Names only: a `--var` value and the `--key` are never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let vars: Vec<&str> = self
            .vars
            .iter()
            .map(|v| v.split_once('=').map_or("…", |(name, _)| name))
            .collect();
        f.debug_struct("DeployArgs")
            .field("repository", &self.repository)
            .field("dir", &self.dir)
            .field("git_ref", &self.git_ref)
            .field("root", &self.root)
            .field("project", &self.project)
            .field("environment", &self.environment)
            .field("name", &self.name)
            .field("target", &self.target)
            .field("port", &self.port)
            .field("builder", &self.builder)
            .field("vars", &vars)
            .field("generate", &self.generate)
            .field("database", &self.database)
            .field("domain", &self.domain)
            .field("key", &self.key.as_ref().map(|_| "…"))
            .field("resource", &self.resource)
            .field("commit", &self.commit)
            .field("image", &self.image)
            .field("release", &self.release)
            .finish_non_exhaustive()
    }
}

/// What the person asked, ready to send: the detect input, the plan's choices, the given values
/// and the idempotency key. The values and the key never leave it but in the create's request.
pub(crate) struct Ask {
    detect: Map<String, Value>,
    choices: Map<String, Value>,
    values: BTreeMap<String, String>,
    key: String,
}

impl std::fmt::Debug for Ask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ask")
            .field("detect", &self.detect)
            .field("choices", &self.choices)
            .field("values", &self.values.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// Standard input, read once for a `NAME=-` value.
pub(crate) struct Stdin<'a> {
    /// It is a terminal: a value typed there would show, so none is read from it.
    pub(crate) terminal: bool,
    /// Reads it, at most [`READ_MAX`] bytes ([`read_capped`]).
    pub(crate) read: &'a mut dyn FnMut() -> std::io::Result<String>,
}

/// At most [`READ_MAX`] bytes of `input`, as text: a longer input is cut there, which the value's
/// own check then refuses (the read is bounded).
///
/// # Errors
/// A read that fails, or text that is not UTF-8 within the cap.
pub(crate) fn read_capped(input: impl std::io::Read) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    input.take(READ_MAX).read_to_end(&mut bytes)?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        // Cut inside a character: longer than any value, refused by its length.
        Err(e) if e.as_bytes().len() as u64 >= READ_MAX => {
            Ok(String::from_utf8_lossy(e.as_bytes()).into_owned())
        }
        Err(_) => Err(std::io::Error::from(std::io::ErrorKind::InvalidData)),
    }
}

/// Whether `name` may name a variable (the platform's rule).
fn variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= NAME_MAX
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(v) = value {
        map.insert(key.to_owned(), v);
    }
}

/// Given values by name.
type Values = BTreeMap<String, String>;

/// The variables' value sources (`given`, `generated`) and the given values, by name. An error
/// names a variable only by a valid name, and never shows a value.
fn variables(
    args: &DeployArgs,
    Stdin { terminal, read }: Stdin<'_>,
) -> Result<(Map<String, Value>, Values), String> {
    let mut variables = Map::new();
    let mut values = BTreeMap::new();
    let mut from_stdin: Option<String> = None;
    for raw in &args.vars {
        let Some((name, value)) = raw.split_once('=') else {
            return Err(
                "a `--var` is NAME=value, or NAME=- to read the value from standard input".into(),
            );
        };
        if !variable_name(name) {
            return Err(format!(
                "a `--var` name is [A-Za-z_][A-Za-z0-9_]*, at most {NAME_MAX} characters"
            ));
        }
        if variables.contains_key(name) {
            return Err(format!("`{name}` is named twice"));
        }
        variables.insert(name.to_owned(), json!("given"));
        if value == "-" {
            if let Some(first) = &from_stdin {
                return Err(format!(
                    "only one value is read from standard input, and `{first}` is"
                ));
            }
            from_stdin = Some(name.to_owned());
        } else {
            values.insert(name.to_owned(), value.to_owned());
        }
    }
    // `--plan` sends no value, so it reads none.
    if let Some(name) = from_stdin.filter(|_| !args.plan) {
        if terminal {
            return Err(format!(
                "`--var {name}=-` reads the value from standard input: pipe it in (typed here, it would show)"
            ));
        }
        let text = read().map_err(|e| format!("standard input: {}", e.kind()))?;
        let value = text
            .strip_suffix('\n')
            .map_or(text.as_str(), |t| t.strip_suffix('\r').unwrap_or(t));
        if value.len() > VALUE_MAX {
            return Err(format!(
                "the value of `{name}` read from standard input is longer than the platform takes ({VALUE_MAX} bytes)"
            ));
        }
        values.insert(name, value.to_owned());
    }
    for name in &args.generate {
        if !variable_name(name) {
            return Err(format!(
                "a `--generate` name is [A-Za-z_][A-Za-z0-9_]*, at most {NAME_MAX} characters"
            ));
        }
        if variables.contains_key(name) {
            return Err(format!("`{name}` is named twice"));
        }
        variables.insert(name.clone(), json!("generated"));
    }
    Ok((variables, values))
}

/// Reads the arguments into what is sent. An error names a variable only by a valid name, and
/// never shows a value or the key.
///
/// # Errors
/// A `--var` that is not `NAME=value`, a name given twice, more than one value from standard
/// input or one from a terminal, a key the platform would refuse.
pub(crate) fn ask(args: &DeployArgs, stdin: Stdin<'_>) -> Result<Ask, String> {
    let repository = args
        .repository
        .clone()
        .ok_or("name the repository (or an image), or give `--dir`")?;
    let (variables, values) = variables(args, stdin)?;
    let key = match &args.key {
        Some(k)
            if k.is_empty() || k.len() > KEY_MAX || !k.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            return Err(format!(
                "`--key` is 1 to {KEY_MAX} visible ASCII characters, without spaces"
            ));
        }
        Some(k) => k.clone(),
        None => ulid::Ulid::new().to_string(),
    };
    let mut detect = Map::new();
    detect.insert("repository".into(), json!(repository));
    put(&mut detect, "ref", args.git_ref.clone().map(Value::from));
    put(&mut detect, "root", args.root.clone().map(Value::from));
    put(&mut detect, "port", args.port.map(Value::from));
    put(&mut detect, "target", args.target.clone().map(Value::from));
    put(
        &mut detect,
        "builder",
        args.builder.clone().map(Value::from),
    );
    detect.insert("surface".into(), json!("cli"));
    let mut choices = Map::new();
    put(
        &mut choices,
        "project",
        args.project.clone().map(Value::from),
    );
    put(
        &mut choices,
        "environment",
        args.environment.clone().map(Value::from),
    );
    put(&mut choices, "name", args.name.clone().map(Value::from));
    put(
        &mut choices,
        "database",
        args.database.clone().map(Value::from),
    );
    put(&mut choices, "domain", args.domain.clone().map(Value::from));
    if args.no_push {
        choices.insert("push".into(), json!(false));
    }
    if !variables.is_empty() {
        choices.insert("variables".into(), Value::Object(variables));
    }
    Ok(Ask {
        detect,
        choices,
        values,
        key,
    })
}

/// The platform this command talks to: `ONE_URL` with `ONE_API_KEY`, as every platform command.
pub(crate) struct Platform {
    base: String,
    key: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for Platform {
    /// The address without what may carry a credential (a user and password, a query, a fragment);
    /// never the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let base = reqwest::Url::parse(&self.base).map_or_else(
            |_| "(an address that does not parse)".to_owned(),
            |mut url| {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.to_string()
            },
        );
        f.debug_struct("Platform")
            .field("base", &base)
            .finish_non_exhaustive()
    }
}

/// One answer of the platform.
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) body: Value,
}

impl Platform {
    /// The platform at `base`, as the holder of the API key `key`.
    ///
    /// # Errors
    /// When the HTTP client cannot be built.
    pub(crate) fn new(base: &str, key: String) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("the HTTP client")?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            key,
            http,
        })
    }

    /// The platform `ONE_URL` names, as the holder of `ONE_API_KEY`.
    ///
    /// # Errors
    /// When either is not set, or the HTTP client cannot be built.
    pub(crate) fn from_env() -> anyhow::Result<Self> {
        let url = std::env::var("ONE_URL").context("ONE_URL is not set")?;
        let key = std::env::var("ONE_API_KEY").context("ONE_API_KEY is not set")?;
        Self::new(&url, key)
    }

    /// Sends one request. The error of a request that went wrong never names the address (an
    /// address may carry credentials).
    ///
    /// # Errors
    /// When the platform cannot be reached.
    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> anyhow::Result<Answer> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.key);
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(key) = idempotency_key {
            request = request.header("idempotency-key", key);
        }
        let response = request
            .send()
            .await
            .map_err(|e| anyhow!("reach the platform: {}", e.without_url()))?;
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        Ok(Answer { status, body })
    }
}

/// Where the command writes and what it reads: the process's streams, or a test's buffers.
pub(crate) struct Io<'a> {
    pub(crate) out: &'a mut dyn Write,
    pub(crate) err: &'a mut dyn Write,
    /// Standard input is a terminal, so a question can be asked there.
    pub(crate) terminal: bool,
    pub(crate) answer: &'a mut dyn BufRead,
}

/// How the command follows a flow.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    /// Between two reads.
    pub(crate) every: Duration,
    /// In all.
    pub(crate) max: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            every: POLL,
            max: FOLLOW_MAX,
        }
    }
}

/// Why the command stopped short: how it ends, and the line it says on standard error.
struct Stop {
    ending: Ending,
    said: String,
}

impl Stop {
    /// The platform or the person refused: `refused: …`.
    fn refused(ending: Ending, why: impl std::fmt::Display) -> Self {
        Self {
            ending,
            said: format!("refused: {why}"),
        }
    }

    /// Something went wrong: `error: …`.
    fn error(ending: Ending, e: &anyhow::Error) -> Self {
        Self {
            ending,
            said: format!("error: {e:#}"),
        }
    }

    /// Something went wrong before the create: nothing was created by this run, so it ends
    /// [`Ending::Refused`] (exit 1).
    fn before_create(e: &anyhow::Error) -> Self {
        Self {
            ending: Ending::Refused,
            said: format!("error: {e:#}; nothing was created"),
        }
    }
}

/// A refusal the platform answered, as the person reads it.
fn detail(body: &Value) -> String {
    body["detail"]
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned)
}

/// One call before the create (the detection, the plan), not retried: its body when it succeeded.
/// Nothing is created by this run before the create, so any other answer, and a platform that
/// cannot be reached, ends [`Ending::Refused`] (exit 1).
async fn call(
    platform: &Platform,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, Stop> {
    let answer = platform
        .send(method, path, body, None)
        .await
        .map_err(|e| Stop::before_create(&e))?;
    match answer.status {
        200..=299 => Ok(answer.body),
        500.. => Err(Stop::before_create(&anyhow!(
            "the platform answered {}: {}",
            answer.status,
            detail(&answer.body)
        ))),
        _ => Err(Stop::refused(
            Ending::Refused,
            format!("{}; nothing was created", detail(&answer.body)),
        )),
    }
}

fn lines_to(out: &mut dyn Write, lines: &[String]) {
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// A finding as one line.
fn finding_lines(findings: &Value) -> Vec<String> {
    findings
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            format!(
                "  {:<8} {} {}: {}",
                text(&f["level"]),
                text(&f["code"]),
                text(&f["subject"]),
                text(&f["fix"])
            )
        })
        .collect()
}

fn app_lines(app: &Value, source: &Value, lines: &mut Vec<String>) {
    let facts: Vec<&str> = app["detected"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let kind = if facts.is_empty() {
        "check required".to_owned()
    } else {
        facts.join(" · ")
    };
    lines.push(format!("detected   .works/works.yml · {kind}"));
    lines.push("guessed    none".to_owned());
    lines.push("targets    none verified for this App".to_owned());
    for issue in app["issues"].as_array().into_iter().flatten().take(5) {
        lines.push(format!(
            "  {} at line {}, column {}",
            text(&issue["code"]),
            issue["line"],
            issue["column"]
        ));
    }

    if app["status"] == "app_document.required"
        && source["visibility"] == "public"
        && source["host"] == "github"
        && let Some(url) = source["html_url"].as_str()
        && let Ok(release) = ever_one_app_release::Source::parse(url)
        && release.tag().is_none()
        && source["repo"]
            .as_str()
            .is_some_and(|repo| repo.eq_ignore_ascii_case(release.slug()))
    {
        lines.push("If a signed release exists, install the latest release locally. Its commit may differ from this branch.".to_owned());
        lines.push(format!("  ever one install {}", release.repository()));
    }
}

fn read_lines(read: &Value, lines: &mut Vec<String>) {
    if read.is_object() {
        lines.push(format!(
            "read       {} files, {} bytes{}",
            read["files"],
            read["bytes"],
            if read["truncated"] == true {
                " (the listing was cut)"
            } else {
                ""
            }
        ));
        for path in read["skipped"].as_array().into_iter().flatten() {
            lines.push(format!(
                "skipped    {}: larger than a read allows, never read",
                text(path)
            ));
        }
    }
}

/// What a detection says, as lines (a repository's, or a local folder's analysis).
pub(crate) fn detection_lines(d: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let source = &d["source"];
    if let Some(image) = source["image"].as_str() {
        lines.push(format!("image      {image}"));
    } else if let Some(repo) = source["repo"].as_str() {
        let commit = source["commit"]
            .as_str()
            .map(|c| format!(" ({})", c.get(..12).unwrap_or(c)))
            .unwrap_or_default();
        lines.push(format!(
            "repository {}:{repo} at {}{commit}",
            text(&source["host"]),
            source["ref"].as_str().unwrap_or("the default branch")
        ));
    } else if let Some(address) = source["address"].as_str() {
        lines.push(format!("repository {address}: not found, or private"));
    }
    if let Some(app) = d.get("app_document").filter(|v| v.is_object()) {
        app_lines(app, source, &mut lines);
        read_lines(&d["read"], &mut lines);
        return lines;
    }
    let what: Vec<&str> = [&d["kind"], &d["framework"], &d["plan"]["language"]]
        .into_iter()
        .filter_map(Value::as_str)
        .collect();
    lines.push(if what.is_empty() {
        "detected   nothing that says what to run".to_owned()
    } else {
        format!("detected   {}", what.join(" · "))
    });
    if let Some(root) = d["root"].as_str().filter(|r| !r.is_empty()) {
        lines.push(format!("root       {root}"));
    }
    for step in ["install", "build", "start"] {
        if let Some(command) = d["plan"][step].as_str() {
            lines.push(format!("{step:<10} {command}"));
        }
    }
    if let Some(port) = d["port"].as_u64() {
        lines.push(format!("port       {port}"));
    }
    for want in d["wants"].as_array().into_iter().flatten() {
        let because: Vec<&str> = want["because"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        lines.push(format!(
            "wants      {} {} ({})",
            text(&want["kind"]),
            text(&want["engine"]),
            because.join(", ")
        ));
    }
    let variables: Vec<String> = d["variables"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| {
            let mut traits = Vec::new();
            if v["required"] == true {
                traits.push("required");
            }
            if v["secret_like"] == true {
                traits.push("secret");
            }
            if v["has_default"] == true {
                traits.push("has a default");
            }
            if let Some(by) = v["provided_by"].as_str() {
                traits.push(by);
            }
            if traits.is_empty() {
                text(&v["name"]).to_owned()
            } else {
                format!("{} ({})", text(&v["name"]), traits.join(", "))
            }
        })
        .collect();
    if !variables.is_empty() {
        lines.push(format!("variables  {}", variables.join(", ")));
    }
    read_lines(&d["read"], &mut lines);
    lines
}

/// What the detector makes of a local folder, as lines: the detection and its findings (a
/// repository's findings are printed with its plan, which carries them).
pub(crate) fn folder_lines(analysis: &Value) -> Vec<String> {
    let mut lines = detection_lines(analysis);
    let findings = finding_lines(&analysis["findings"]);
    if !findings.is_empty() {
        lines.push("findings".into());
        lines.extend(findings);
    }
    lines
}

/// A reason a plan or a flow deploys nothing, with what it means.
fn explained(reason: &str) -> String {
    let means = match reason {
        "builder_unavailable" => "this installation has no builder for a repository",
        "deploy_unavailable" => "this installation cannot deploy",
        // A plan recorded before a stack was planned as one resource.
        "stack_unavailable" => "a flow did not deploy a stack yet",
        "action_unavailable" => "an action it needs is not installed here",
        "not_deployed" => "the flow started no deployment",
        _ => return reason.to_owned(),
    };
    format!("{reason} ({means})")
}

/// Why `plan` deploys nothing, or `None` when it deploys: its deploy's skip reason, or its
/// resource's when it makes none.
fn no_deploy(plan: &Value) -> Option<String> {
    let listed = |key: &str| plan[key].as_array().map(Vec::as_slice).unwrap_or_default();
    if listed("operations").iter().any(|o| o["op"] == "deploy") {
        return None;
    }
    let skipped = listed("skipped");
    let reason = |op: &str| {
        skipped
            .iter()
            .find(|s| s["op"] == op)
            .and_then(|s| s["reason"].as_str())
    };
    Some(match (reason("deploy"), reason("create_resource")) {
        (Some(why), _) => explained(why),
        (None, Some(why)) => format!("it makes no resource: {}", explained(why)),
        (None, None) => "it has no deploy".to_owned(),
    })
}

/// What a plan does, as lines.
fn plan_lines(plan: &Value) -> Vec<String> {
    let ops = plan["operations"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let hash = text(&plan["plan_hash"]);
    let mut lines = vec![format!(
        "plan       {} operation{} (plan_hash {})",
        ops.len(),
        if ops.len() == 1 { "" } else { "s" },
        hash.get(..12).unwrap_or(hash)
    )];
    for o in ops {
        lines.push(format!(
            "  {:>2} {} {}{}",
            o["seq"],
            text(&o["op"]),
            text(&o["subject"]),
            if o["reuse"] == true { " (reused)" } else { "" }
        ));
    }
    if let Some(why) = no_deploy(plan) {
        lines.push(format!(
            "deploys    nothing: {why}; the flow makes the objects above and runs nothing"
        ));
    }
    let skipped = plan["skipped"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !skipped.is_empty() {
        lines.push("skipped".into());
        for s in skipped {
            let (op, subject, reason) = (text(&s["op"]), text(&s["subject"]), text(&s["reason"]));
            // A variable left to the app's default is offered.
            let offer = if op == "set_variable" && reason == "app_default" {
                format!(" (the app's own default; `--var {subject}=…` sets it)")
            } else {
                String::new()
            };
            lines.push(format!("  {op} {subject}: {reason}{offer}"));
        }
    }
    let findings = finding_lines(&plan["findings"]);
    if !findings.is_empty() {
        lines.push("findings".into());
        lines.extend(findings);
    }
    let never: Vec<&str> = plan["not_done"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !never.is_empty() {
        lines.push(format!("never      {}", never.join("; ")));
    }
    let next: Vec<&str> = plan["next_actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    lines.push(format!("next       {}", next.join(", ")));
    lines
}

/// One step of a flow, as a line.
fn step_line(step: &Value) -> String {
    let object = step["object"]
        .as_str()
        .map(|o| format!(" {o}"))
        .unwrap_or_default();
    let error = step["error"]
        .as_str()
        .map(|e| format!(": {e}"))
        .unwrap_or_default();
    format!(
        "  {:>2} {} {}: {}{object}{error}",
        step["seq"],
        text(&step["op"]),
        text(&step["subject"]),
        text(&step["state"])
    )
}

/// What a flow that ended says: its result, or what failed and what to do next.
fn ending_lines(view: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let result = &view["result"];
    if view["status"] == "succeeded" {
        // A flow that made no deployment never says "deployed".
        let reason = result["address_reason"].as_str();
        lines.push(
            match (result["deployment"].is_null(), result["address"].as_str()) {
                (true, _) => format!(
                    "created    nothing deployed: {}",
                    explained(reason.unwrap_or("not_deployed"))
                ),
                (false, Some(address)) => format!("deployed   {address}"),
                (false, None) => {
                    format!("deployed   no address yet: {}", reason.unwrap_or("none"))
                }
            },
        );
        if let Some(commit) = result["commit"].as_str() {
            lines.push(format!("commit     {commit}"));
        }
        if let Some(project) = result["project"].as_str() {
            lines.push(format!(
                "project    {project} / {}",
                text(&result["environment"])
            ));
        }
        return lines;
    }
    lines.push(format!("the flow {}", text(&view["status"])));
    for step in view["steps"].as_array().into_iter().flatten() {
        if step["state"] == "failed" {
            lines.push(step_line(step));
        }
    }
    let diagnosis = &view["diagnosis"];
    if diagnosis.is_object() {
        lines.push(format!("cause      {}", text(&diagnosis["cause"])));
        if let Some(fix) = diagnosis["fix"].as_str() {
            lines.push(format!("fix        {fix}"));
        }
        if let Some(next) = diagnosis["next"].as_str() {
            lines.push(format!("next       {next}"));
        }
    }
    for kept in result["kept"].as_array().into_iter().flatten() {
        lines.push(format!(
            "kept       {} {}: {}",
            text(&kept["op"]),
            text(&kept["object"]),
            text(&kept["why"])
        ));
    }
    lines
}

/// What the create answered: the flow (`flow`, `status`, `poll`).
struct Created {
    body: Value,
    /// The idempotency key had already made this flow, for this same request (an earlier run of
    /// the command with the same `--key`): it is that flow which is followed.
    earlier: bool,
}

/// The flow a `409 idempotency_mismatch` names (the caller's own: keys are per caller). It is this
/// run's only when the platform says it answers this same request (`same_request`, computed there
/// from what each flow stored). For another request, or when the platform does not say, nothing is
/// followed: the run is refused (exit 1), naming that flow.
fn key_answer(body: &Value) -> Result<Created, Stop> {
    match body["flow"].as_str() {
        Some(_) if body["same_request"] == true => Ok(Created {
            body: json!({ "flow": body["flow"], "status": body["flow_status"],
                          "poll": body["poll"] }),
            earlier: true,
        }),
        Some(flow) => Err(Stop::refused(
            Ending::KeyUsedElsewhere,
            format!(
                "this --key was used for another request: it answers your flow {flow} ({}); nothing was created: use another --key",
                text(&body["flow_status"])
            ),
        )),
        None => Err(Stop::refused(
            Ending::KeyUsedElsewhere,
            format!("{}; nothing was created: use another --key", detail(body)),
        )),
    }
}

/// The create, sent again after a failure with the same idempotency key (the platform answers the
/// first one's flow); `plan_changed` and `plan_blocked` are refusals, never retried. A key that
/// already made a flow answers that flow: [`key_answer`]. A create the platform never answered may
/// have made the flow: it ends [`Ending::CreateUnanswered`] (exit 2), naming it. Once one attempt
/// went unanswered (no answer, or a 5xx), a later refusal that is not the key's answer (a gateway's
/// 429, a key revoked meanwhile) does not show that nothing was created, so it ends unanswered too,
/// never "nothing was created".
async fn create(
    platform: &Platform,
    body: &Value,
    key: &str,
    io: &mut Io<'_>,
) -> Result<Created, Stop> {
    let mut last = anyhow!("the create was not answered");
    let mut unanswered = false;
    for attempt in 0..CREATE_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(u64::from(attempt))).await;
        }
        match platform
            .send(Method::POST, "/v1/deploy-flow/flows", Some(body), Some(key))
            .await
        {
            Ok(a) if (200..300).contains(&a.status) => {
                return Ok(Created {
                    body: a.body,
                    earlier: false,
                });
            }
            Ok(a) if a.status >= 500 => {
                unanswered = true;
                last = anyhow!("the platform answered {}: {}", a.status, detail(&a.body));
            }
            Ok(a) if a.body["reason"] == "idempotency_mismatch" => return key_answer(&a.body),
            Ok(a) if unanswered => {
                return Err(not_answered(
                    &anyhow!(
                        "{last:#}; then the platform answered {}: {}",
                        a.status,
                        detail(&a.body)
                    ),
                    body,
                ));
            }
            Ok(a) => {
                return Err(match a.body["reason"].as_str() {
                    Some("plan_changed") => Stop::refused(
                        Ending::PlanChanged,
                        "the plan changed since it was shown: run the command again to see the new one; nothing was created",
                    ),
                    Some("plan_blocked") => {
                        lines_to(io.err, &finding_lines(&a.body["findings"]));
                        Stop::refused(
                            Ending::Blocked,
                            "a blocker stands (see above): nothing was created",
                        )
                    }
                    _ => Stop::refused(
                        Ending::Refused,
                        format!("{}; nothing was created", detail(&a.body)),
                    ),
                });
            }
            Err(e) => {
                unanswered = true;
                last = e;
            }
        }
    }
    Err(not_answered(
        &anyhow!("{last:#}; the create was not answered after {CREATE_ATTEMPTS} attempts"),
        body,
    ))
}

/// A create that may have made its flow without this run knowing it: [`Ending::CreateUnanswered`]
/// (exit 2), naming the flow and how to read it.
fn not_answered(why: &anyhow::Error, body: &Value) -> Stop {
    let flow = text(&body["flow"]);
    Stop::error(
        Ending::CreateUnanswered,
        &anyhow!(
            "{why:#}: the flow {flow} may have been created; read it with `ever-one call deploy-flow.get '{{\"flow\":\"{flow}\"}}'`"
        ),
    )
}

/// What a command that stops following says: the flow goes on without it, how to read it, and how
/// to cancel it.
fn still_running(flow: &str, program: Option<&str>) -> String {
    let cancel = program.map_or_else(
        || {
            "cancel it with `ever-one programs cancel <program>`, the `program` its view names"
                .to_owned()
        },
        |p| format!("cancel it with `ever-one programs cancel {p}`"),
    );
    format!(
        "the flow {flow} may still be running: read it with `ever-one call deploy-flow.get '{{\"flow\":\"{flow}\"}}'`; {cancel}"
    )
}

/// The flow `key` already made, the caller's own (keys are per caller), asked with a create that
/// names no plan hash, which can never make anything: the platform answers the key's flow before it
/// reads a plan (`409 idempotency_mismatch`: the key's request held a plan hash), or refuses the
/// create (`400`, `plan_hash` is required) when the key made none. No value is sent. `None` when
/// the key made no flow or the platform did not say; a flow that answers another request is a
/// refusal ([`key_answer`]), so a blocked run never ends 0 because some earlier flow of its key
/// succeeded.
async fn key_flow(
    platform: &Platform,
    body: &Map<String, Value>,
    key: &str,
) -> Result<Option<Created>, Stop> {
    let Ok(answer) = platform
        .send(
            Method::POST,
            "/v1/deploy-flow/flows",
            Some(&Value::Object(body.clone())),
            Some(key),
        )
        .await
    else {
        return Ok(None);
    };
    if answer.status == 409
        && answer.body["reason"] == "idempotency_mismatch"
        && answer.body["flow"].is_string()
    {
        key_answer(&answer.body).map(Some)
    } else {
        Ok(None)
    }
}

/// Follows a flow until it ends; its last view. A follow that stops short ends
/// [`Ending::NotFollowed`] (exit 2: the flow exists); `last` then holds the last view it read, if
/// any (what an earlier flow ran is said even so).
async fn follow(
    platform: &Platform,
    flow: &str,
    io: &mut Io<'_>,
    pace: Pace,
    print: bool,
    last: &mut Option<Value>,
) -> Result<Value, Stop> {
    let path = format!("/v1/deploy-flow/flows/{flow}");
    let started = tokio::time::Instant::now();
    let mut shown: BTreeMap<String, String> = BTreeMap::new();
    let mut failures = 0;
    let mut program: Option<String> = None;
    if print {
        let _ = writeln!(io.out, "following  {flow}");
    }
    loop {
        match platform.send(Method::GET, &path, None, None).await {
            Ok(a) if (200..300).contains(&a.status) => {
                failures = 0;
                if let Some(p) = a.body["program"].as_str() {
                    program = Some(p.to_owned());
                }
                if print {
                    for step in a.body["steps"].as_array().into_iter().flatten() {
                        let line = step_line(step);
                        let seq = step["seq"].to_string();
                        if step["state"] != "pending" && shown.get(&seq) != Some(&line) {
                            let _ = writeln!(io.out, "{line}");
                            shown.insert(seq, line);
                        }
                    }
                }
                if matches!(
                    a.body["status"].as_str(),
                    Some("succeeded" | "failed" | "canceled")
                ) {
                    return Ok(a.body);
                }
                *last = Some(a.body);
            }
            Ok(a) if a.status < 500 && a.status != 429 => {
                return Err(Stop::refused(
                    Ending::NotFollowed,
                    format!(
                        "{}; {}",
                        detail(&a.body),
                        still_running(flow, program.as_deref())
                    ),
                ));
            }
            Ok(a) => {
                failures += 1;
                if failures >= FOLLOW_FAILURES_MAX {
                    return Err(Stop::error(
                        Ending::NotFollowed,
                        &anyhow!(
                            "the platform answered {}: {}; {}",
                            a.status,
                            detail(&a.body),
                            still_running(flow, program.as_deref())
                        ),
                    ));
                }
            }
            Err(e) => {
                failures += 1;
                if failures >= FOLLOW_FAILURES_MAX {
                    return Err(Stop::error(
                        Ending::NotFollowed,
                        &anyhow!("{e:#}; {}", still_running(flow, program.as_deref())),
                    ));
                }
            }
        }
        if started.elapsed() >= pace.max {
            return Err(Stop::error(
                Ending::NotFollowed,
                &anyhow!(
                    "followed for {} minutes, the flow is still applying; {}",
                    pace.max.as_secs() / 60,
                    still_running(flow, program.as_deref())
                ),
            ));
        }
        tokio::time::sleep(pace.every).await;
    }
}

/// A plan that is not blocked: under `--plan` it ends here; under `--yes` one that deploys nothing
/// is refused; otherwise the question, then the create. `Ok(Err(ending))` when nothing was created.
async fn create_planned(
    platform: &Platform,
    args: &DeployArgs,
    ask: &Ask,
    io: &mut Io<'_>,
    plan: &Value,
    nothing: Option<&str>,
    mut body: Map<String, Value>,
) -> Result<Result<Created, Ending>, Stop> {
    if args.plan {
        if args.key.is_some() && !args.json {
            let _ = writeln!(
                io.out,
                "key        given: a create with it answers the flow it already made, if any"
            );
        }
        return Ok(Err(Ending::Planned));
    }
    // Nobody reads the plan under `--yes`: one that deploys nothing is refused before anything is
    // made, unless `--allow-no-deploy` asks for it (a person who confirms read it).
    if let Some(why) = nothing
        && args.yes
        && !args.allow_no_deploy
    {
        return Err(Stop::refused(
            Ending::DeploysNothing,
            format!(
                "this plan would deploy nothing: {why}; nothing was created \
                 (`--allow-no-deploy` creates its objects anyway)"
            ),
        ));
    }
    let count = plan["operations"].as_array().map_or(0, Vec::len);
    let question = format!(
        "Create what the plan says ({count} operation{}{})?",
        if count == 1 { "" } else { "s" },
        if nothing.is_some() {
            "; it deploys nothing"
        } else {
            ""
        }
    );
    match crate::discovery_cli::confirmed(
        args.yes,
        io.terminal,
        &question,
        &mut io.answer,
        &mut io.err,
    ) {
        Ok(true) => {}
        Ok(false) => {
            let _ = writeln!(io.err, "nothing was created");
            return Ok(Err(Ending::NotConfirmed));
        }
        Err(why) => return Err(Stop::refused(Ending::NotConfirmed, why)),
    }
    body.insert("plan_hash".into(), plan["plan_hash"].clone());
    if !ask.values.is_empty() {
        body.insert("values".into(), json!(ask.values));
    }
    create(platform, &Value::Object(body), &ask.key, io)
        .await
        .map(Ok)
}

/// What a run says when its `--key` already made this same request's flow: that flow is followed,
/// or with `--no-wait` named. One that already ended failed or canceled is named and never
/// followed: the request failed, so the run ends [`Ending::FlowFailed`] (exit 2), saying to use
/// another `--key` to try again.
fn earlier_flow(
    created: &Created,
    flow: &str,
    no_wait: bool,
    io: &mut Io<'_>,
    doc: &mut Map<String, Value>,
) -> Option<Ending> {
    let read = format!("ever-one call deploy-flow.get '{{\"flow\":\"{flow}\"}}'");
    let status = text(&created.body["status"]);
    doc.insert("earlier".into(), json!(true));
    if matches!(status, "failed" | "canceled") {
        doc.insert("deployed".into(), json!(false));
        let _ = writeln!(
            io.err,
            "this --key already made your flow {flow} for this same request, and it ended {status}: nothing else was created; use another --key to try again (read it with `{read}`)"
        );
        return Some(Ending::FlowFailed);
    }
    let _ = writeln!(
        io.err,
        "this --key already made your flow {flow} ({status}) for this same request: {}",
        if no_wait {
            format!("nothing else was created; read it with `{read}`")
        } else {
            "nothing else was created; following it".to_owned()
        }
    );
    None
}

/// Detect, plan, ask, create, follow; how it ended. With `--json` what it read (the detection,
/// the plan and the flow, never a value) is printed once at the end.
async fn flow(
    platform: &Platform,
    args: &DeployArgs,
    ask: &Ask,
    io: &mut Io<'_>,
    pace: Pace,
    doc: &mut Map<String, Value>,
) -> Result<Ending, Stop> {
    let print = !args.json;
    let detected = call(
        platform,
        Method::POST,
        "/v1/deploy-flow/detect",
        Some(&Value::Object(ask.detect.clone())),
    )
    .await?;
    let flow = detected["flow"]
        .as_str()
        .ok_or_else(|| Stop::before_create(&anyhow!("the platform answered no flow: {detected}")))?
        .to_owned();
    doc.insert("detection".into(), detected["detection"].clone());
    if print {
        lines_to(io.out, &detection_lines(&detected["detection"]));
    }
    let mut body = ask.choices.clone();
    body.insert("flow".into(), json!(flow));
    let plan = call(
        platform,
        Method::POST,
        "/v1/deploy-flow/plans",
        Some(&Value::Object(body.clone())),
    )
    .await?;
    doc.insert("plan".into(), plan.clone());
    // Whether the plan deploys anything, said in the printout and in the JSON document.
    let nothing = no_deploy(&plan);
    doc.insert("deploys".into(), json!(nothing.is_none()));
    if print {
        lines_to(io.out, &plan_lines(&plan));
    }
    let created = if plan["blocked"] == true {
        // A second run of a command whose first run made its objects is blocked by them
        // (`name.taken`), and its `--key` may answer the flow that first run made: that flow is
        // followed when it answers this same request. Never under `--plan`, which sends nothing
        // with the key.
        let earlier = match &args.key {
            Some(_) if !args.plan => key_flow(platform, &body, &ask.key).await,
            _ => Ok(None),
        };
        if !matches!(earlier, Ok(Some(_))) && !print {
            lines_to(io.err, &finding_lines(&plan["findings"]));
        }
        let Some(earlier) = earlier? else {
            let _ = writeln!(io.err, "blocked: nothing was created");
            return Ok(Ending::Blocked);
        };
        earlier
    } else {
        match create_planned(platform, args, ask, io, &plan, nothing.as_deref(), body).await? {
            Ok(created) => created,
            Err(ending) => return Ok(ending),
        }
    };
    doc.insert("flow".into(), created.body.clone());
    let flow = created.body["flow"]
        .as_str()
        .unwrap_or(flow.as_str())
        .to_owned();
    let read = format!("ever-one call deploy-flow.get '{{\"flow\":\"{flow}\"}}'");
    if created.earlier {
        // The key's own flow, made by an earlier run for this same request; this run's plan made
        // nothing.
        if let Some(ending) = earlier_flow(&created, &flow, args.no_wait, io, doc) {
            // What this run asked that the flow did not take is said even when that flow ended
            // failed or canceled. It is not read then, so only the values.
            not_applied(io, doc, &flow, None, &detected["detection"], &ask.values);
            return Ok(ending);
        }
    } else if !print {
        // The flow's id as soon as the create answers, also under `--json` (on standard error:
        // standard output holds one JSON document at the end), so an interrupted run still names
        // it.
        let _ = writeln!(io.err, "started    {flow}");
    }
    if args.no_wait {
        if print {
            let label = if created.earlier { "flow" } else { "started" };
            let _ = writeln!(io.out, "{label:<10} {flow}: read it with `{read}`");
        }
        if created.earlier {
            not_applied(io, doc, &flow, None, &detected["detection"], &ask.values);
        }
        return Ok(Ending::Started);
    }
    let (ending, seen) = followed(platform, &flow, created.earlier, io, pace, print, doc).await?;
    if created.earlier {
        not_applied(
            io,
            doc,
            &flow,
            seen.as_ref(),
            &detected["detection"],
            &ask.values,
        );
    }
    Ok(ending)
}

/// Follows `flow` until it ends and says how it ended; also the flow as last read. A follow of the
/// `--key`'s earlier flow (`earlier`) that stops short ends as the stop does, said, with the last
/// view it read, so what this run asked that the flow did not take is said after the ending even
/// so.
async fn followed(
    platform: &Platform,
    flow: &str,
    earlier: bool,
    io: &mut Io<'_>,
    pace: Pace,
    print: bool,
    doc: &mut Map<String, Value>,
) -> Result<(Ending, Option<Value>), Stop> {
    let mut last = None;
    match follow(platform, flow, io, pace, print, &mut last).await {
        Ok(ended) => Ok((ended_as(&ended, print, io, doc), Some(ended))),
        Err(stop) if earlier => {
            let _ = writeln!(io.err, "{}", stop.said);
            Ok((stop.ending, last))
        }
        Err(stop) => Err(stop),
    }
}

/// How a followed flow ended, said: its ending lines (on standard output when it succeeded and the
/// run prints, on standard error when it did not), and in the document the flow as it ended and
/// whether something was deployed.
fn ended_as(ended: &Value, print: bool, io: &mut Io<'_>, doc: &mut Map<String, Value>) -> Ending {
    doc.insert("flow".into(), ended.clone());
    let deployed = ended["status"] == "succeeded" && !ended["result"]["deployment"].is_null();
    doc.insert("deployed".into(), json!(deployed));
    let lines = ending_lines(ended);
    if ended["status"] != "succeeded" {
        lines_to(io.err, &lines);
        return Ending::FlowFailed;
    }
    if print {
        lines_to(io.out, &lines);
    }
    if deployed {
        Ending::Deployed
    } else {
        Ending::NothingDeployed
    }
}

/// What this run asked that the `--key`'s earlier flow for this same request, which is what ran,
/// did not take: the commit this run detected when the branch moved since that flow ran (a default
/// the repository's sample file changed moved with it), and the values given again, by name only (a
/// value is never compared, nor shown). Said on standard error after the ending, and in `--json` as
/// `not_applied`; nothing when this run asked nothing new. Also when following it stopped short,
/// from the last view read, and when it had already ended failed or canceled. Under `--no-wait`,
/// and for a flow that had already ended so, the earlier flow is not read, so only the values are
/// said.
fn not_applied(
    io: &mut Io<'_>,
    doc: &mut Map<String, Value>,
    flow: &str,
    view: Option<&Value>,
    detection: &Value,
    values: &BTreeMap<String, String>,
) {
    let mut said = Map::new();
    let ran = view.and_then(|v| {
        v["result"]["commit"]
            .as_str()
            .or_else(|| v["plan"]["source"]["commit"].as_str())
    });
    if let (Some(ran), Some(detected)) = (ran, detection["source"]["commit"].as_str())
        && !(ran.starts_with(detected) || detected.starts_with(ran))
    {
        let _ = writeln!(
            io.err,
            "this run changed nothing: the branch moved since your flow {flow} ran commit {ran}, and this run detected {detected}; that flow is what ran: use another --key to deploy {detected}"
        );
        said.insert("commit".into(), json!({ "ran": ran, "detected": detected }));
    }
    if !values.is_empty() {
        let names: Vec<&str> = values.keys().map(String::as_str).collect();
        let _ = writeln!(
            io.err,
            "this run changed nothing: the values given for {} were not set; your flow {flow} ran with the values its own run gave: use another --key to set them",
            names.join(", ")
        );
        said.insert("values".into(), json!(names));
    }
    if !said.is_empty() {
        doc.insert("not_applied".into(), Value::Object(said));
    }
}

/// `ever-one deploy <repository>` on `platform`; the exit code.
pub(crate) async fn run(
    platform: &Platform,
    args: &DeployArgs,
    ask: &Ask,
    io: &mut Io<'_>,
    pace: Pace,
) -> i32 {
    run_to_its_end(platform, args, ask, io, pace).await.code()
}

/// `ever-one deploy <repository>` on `platform`; how it ended.
pub(crate) async fn run_to_its_end(
    platform: &Platform,
    args: &DeployArgs,
    ask: &Ask,
    io: &mut Io<'_>,
    pace: Pace,
) -> Ending {
    let mut doc = Map::new();
    let ending = match flow(platform, args, ask, io, pace, &mut doc).await {
        Ok(ending) => ending,
        Err(stop) => {
            let _ = writeln!(io.err, "{}", stop.said);
            stop.ending
        }
    };
    if args.json && !doc.is_empty() {
        let _ = writeln!(
            io.out,
            "{}",
            serde_json::to_string_pretty(&Value::Object(doc)).unwrap_or_default()
        );
    }
    ending
}

/// What the detector makes of a local folder, read as a repository is: through the detection's
/// budget (40 files, 2 MiB, 256 KiB a file, 10 s), a file larger than a read allows skipped and
/// named in `read.skipped` (never read, in part or whole), symbolic links never followed,
/// dependencies and build output not listed. Not `MemoryTree::from_dir`, which reads whole files
/// and fails past its caps. The folder's walk and reads check the budget's deadline themselves:
/// they are plain file calls, which the budget's own timeout cannot stop.
///
/// It answers the detector's own wire (its `Finding`s and `Next` codes), not mapped to the
/// pre-flight contract as the API's detection is in `deploy-flow`'s `detect.rs`: the two read the
/// same today (spec 083).
///
/// # Errors
/// The detector's presets, or a folder that cannot be listed.
pub(crate) async fn detect_dir(dir: &Path) -> anyhow::Result<Value> {
    use ever_one_build_detect::{DirTree, Options, analyze, builtin};
    let presets = builtin().map_err(|e| anyhow!("the detector's presets: {e}"))?;
    let options = Options::default();
    let tree = DirTree::new(dir).until(std::time::Instant::now() + options.budget.time);
    let analysis = analyze(&tree, &presets, &options)
        .await
        .map_err(|e| anyhow!("{}: {e}", dir.display()))?;
    serde_json::to_value(&analysis).context("the detection")
}

/// The parser's refusal of `ever-one deploy …`, said without the text of any argument given: a
/// mis-split `--var NAME value` makes the value an argument of its own, which clap's own message
/// repeats. Only this command's flag names are named.
pub(crate) fn usage_error(e: &clap::Error) -> String {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let command = <DeployArgs as clap::Args>::augment_args(clap::Command::new("deploy"));
    // A context string is named only when it is one of this command's own flags.
    let flag = |text: &str| -> Option<String> {
        let word = text.split_whitespace().next()?;
        let long = word.strip_prefix("--")?;
        command
            .get_arguments()
            .any(|a| a.get_long() == Some(long))
            .then(|| word.to_owned())
    };
    let named: Vec<String> = [ContextKind::InvalidArg, ContextKind::PriorArg]
        .into_iter()
        .filter_map(|kind| e.get(kind))
        .flat_map(|value| match value {
            ContextValue::String(s) => vec![s.clone()],
            ContextValue::Strings(list) => list.clone(),
            _ => Vec::new(),
        })
        .filter_map(|text| flag(&text))
        .collect();
    let what = match e.kind() {
        ErrorKind::UnknownArgument => "an argument it does not take (a `--var` is one argument: \
                                       `--var NAME=value`, or `--var NAME=-` with the value piped \
                                       in)"
        .to_owned(),
        ErrorKind::ArgumentConflict if !named.is_empty() => {
            format!("{} together, which it refuses", named.join(" and "))
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation if !named.is_empty() => {
            format!("a value of {} it does not take", named.join(", "))
        }
        ErrorKind::MissingRequiredArgument => {
            "no repository, resource or folder to deploy".to_owned()
        }
        _ if !named.is_empty() => format!("{} as it does not take it", named.join(", ")),
        _ => "arguments it does not take".to_owned(),
    };
    format!(
        "error: `ever-one deploy` was given {what}; no argument is repeated here, so no value \
         shows: see `ever-one deploy --help`"
    )
}

/// `ever-one deploy`: the deploy flow for a repository, spec 031's pipeline for a resource, or
/// spec 029's folder upload with `--dir` ([`mode`]); the exit code.
pub(crate) async fn command(args: DeployArgs) -> i32 {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    match mode(&args) {
        Ok(Mode::Flow) => {}
        Ok(Mode::App) => {
            if let Some(project) = args.app_project.as_deref() {
                return crate::app_link::first_deploy(
                    project,
                    args.target.as_deref(),
                    args.server_group.as_deref(),
                    args.approve_plan.as_deref(),
                    args.plan,
                    args.json,
                )
                .await;
            }
            return crate::app_link::deploy(args.plan, args.yes, args.json).await;
        }
        Ok(Mode::Pipeline(pipeline)) => return crate::deployments_cli::deploy(pipeline).await,
        Ok(Mode::Folder(options)) => return crate::deploy_dir::deploy(options).await,
        Err(why) => {
            let _ = writeln!(stderr, "error: {why}");
            return Ending::Usage.code();
        }
    }
    let terminal = std::io::stdin().is_terminal();
    let mut read = || read_capped(std::io::stdin().lock());
    let ask = match ask(
        &args,
        Stdin {
            terminal,
            read: &mut read,
        },
    ) {
        Ok(ask) => ask,
        Err(why) => {
            let _ = writeln!(stderr, "error: {why}");
            return Ending::Usage.code();
        }
    };
    let platform = match Platform::from_env() {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e:#}");
            return Ending::Usage.code();
        }
    };
    let mut answer = std::io::stdin().lock();
    let mut io = Io {
        out: &mut stdout,
        err: &mut stderr,
        terminal,
        answer: &mut answer,
    };
    run(&platform, &args, &ask, &mut io, Pace::default()).await
}

/// Test support: the arguments of `ever-one deploy …` (`argv` without the binary's name).
///
/// # Panics
/// When clap refuses them.
#[cfg(test)]
pub(crate) fn args_of(argv: &[&str]) -> DeployArgs {
    parsed(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"))
}

#[cfg(test)]
fn parsed(argv: &[&str]) -> Result<DeployArgs, clap::Error> {
    use clap::Parser as _;
    #[derive(clap::Parser)]
    struct Deploy {
        #[command(flatten)]
        args: DeployArgs,
    }
    Deploy::try_parse_from(std::iter::once("deploy").chain(argv.iter().copied())).map(|d| d.args)
}

/// Test support: runs `ever-one deploy …` on `platform` with no terminal (and nothing on standard
/// input unless `stdin` says what); the exit code, standard output and standard error.
#[cfg(test)]
pub(crate) async fn run_captured(
    platform: &Platform,
    argv: &[&str],
    stdin: Option<&str>,
    every: Duration,
) -> (i32, String, String) {
    let deploy = args_of(argv);
    let routed = mode(&deploy);
    assert!(
        matches!(routed, Ok(Mode::Flow)),
        "{argv:?} goes to the deploy flow: {routed:?}"
    );
    let piped = stdin.map(str::to_owned);
    let mut read = move || {
        piped
            .clone()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = match ask(
        &deploy,
        Stdin {
            terminal: false,
            read: &mut read,
        },
    ) {
        Ok(ask) => {
            let mut answer: &[u8] = b"";
            let mut io = Io {
                out: &mut out,
                err: &mut err,
                terminal: false,
                answer: &mut answer,
            };
            run(
                platform,
                &deploy,
                &ask,
                &mut io,
                Pace {
                    every,
                    max: FOLLOW_MAX,
                },
            )
            .await
        }
        Err(why) => {
            let _ = writeln!(err, "error: {why}");
            Ending::Usage.code()
        }
    };
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::{
        ENDINGS, Ending, Io, Mode, Pace, Platform, READ_MAX, Stdin, VALUE_MAX, args_of, ask, mode,
        parsed, read_capped, run, run_captured, run_to_its_end, usage_error,
    };

    #[test]
    fn release_hint_requires_a_matching_public_repository() {
        let mut d = json!({"source":{"repo":"Acme/paper","host":"github","visibility":"public","html_url":"https://github.com/acme/paper"},
              "app_document":{"status":"app_document.required","detected":["app","v2","static"]}});
        let lines = super::detection_lines(&d);
        assert!(
            lines
                .iter()
                .any(|line| line.trim() == "ever one install https://github.com/acme/paper")
        );
        for (field, value) in [
            ("repo", "different/paper"),
            ("visibility", "private"),
            ("host", "other"),
            ("html_url", "https://github.com/acme/paper/releases/tag/v1"),
            ("html_url", "https://github.com/acme/paper;echo"),
        ] {
            let mut other = d.clone();
            other["source"][field] = json!(value);
            assert!(
                !super::detection_lines(&other)
                    .iter()
                    .any(|line| line.contains("ever one install"))
            );
        }
        d["app_document"]["status"] = json!("app_document.invalid");
        assert!(
            !super::detection_lines(&d)
                .iter()
                .any(|line| line.contains("ever one install"))
        );
    }

    /// Between two reads of a flow, in these tests.
    const FAST: Duration = Duration::from_millis(5);

    /// A platform that answers the deploy flow's routes with what a test gives it: every branch of
    /// the command is reached without a database. The flow's view answers in turn, the last one
    /// again.
    struct Mock {
        plan: Value,
        /// The create's answers, in turn, the last one again.
        create: Mutex<VecDeque<(u16, Value)>>,
        /// The commit the detection answers.
        commit: Option<&'static str>,
        views: Mutex<VecDeque<(u16, Value)>>,
        creates: AtomicUsize,
        /// What each create sent.
        bodies: Mutex<Vec<Value>>,
        reads: Mutex<Vec<String>>,
    }

    async fn mock(
        plan: Value,
        create: (u16, Value),
        views: Vec<(u16, Value)>,
    ) -> (Platform, Arc<Mock>) {
        mock_with(plan, vec![create], views, None).await
    }

    /// [`mock`] whose create answers `creates` in turn and whose detection answers `commit`.
    async fn mock_with(
        plan: Value,
        creates: Vec<(u16, Value)>,
        views: Vec<(u16, Value)>,
        commit: Option<&'static str>,
    ) -> (Platform, Arc<Mock>) {
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        let state = Arc::new(Mock {
            plan,
            create: Mutex::new(creates.into()),
            commit,
            views: Mutex::new(views.into()),
            creates: AtomicUsize::new(0),
            bodies: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
        });
        let status = |code: u16| StatusCode::from_u16(code).unwrap();
        let router = Router::new()
            .route(
                "/v1/deploy-flow/detect",
                post(move |State(m): State<Arc<Mock>>| async move {
                    (
                        StatusCode::CREATED,
                        Json(json!({ "flow": "dfl_new", "detection": { "kind": "app",
                            "source": { "host": "fake", "repo": "acme/shop",
                                        "commit": m.commit } } })),
                    )
                }),
            )
            .route(
                "/v1/deploy-flow/plans",
                // A plan with `__status` answers that status (a platform failing before the
                // create).
                post(move |State(m): State<Arc<Mock>>| async move {
                    let code = m
                        .plan
                        .get("__status")
                        .and_then(Value::as_u64)
                        .and_then(|c| u16::try_from(c).ok())
                        .unwrap_or(200);
                    (status(code), Json(m.plan.clone()))
                }),
            )
            .route(
                "/v1/deploy-flow/flows",
                post(
                    move |State(m): State<Arc<Mock>>, Json(body): Json<Value>| async move {
                        m.creates.fetch_add(1, Ordering::SeqCst);
                        m.bodies.lock().unwrap().push(body);
                        let (code, answer) = {
                            let mut answers = m.create.lock().unwrap();
                            if answers.len() > 1 {
                                answers.pop_front().unwrap()
                            } else {
                                answers.front().cloned().unwrap()
                            }
                        };
                        (status(code), Json(answer))
                    },
                ),
            )
            .route(
                "/v1/deploy-flow/flows/{flow}",
                get(
                    move |State(m): State<Arc<Mock>>, Path(flow): Path<String>| async move {
                        m.reads.lock().unwrap().push(flow);
                        let (code, body) = {
                            let mut views = m.views.lock().unwrap();
                            if views.len() > 1 {
                                views.pop_front().unwrap()
                            } else {
                                views.front().cloned().unwrap()
                            }
                        };
                        (status(code), Json(body))
                    },
                ),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (Platform::new(&base, "a-key".into()).unwrap(), state)
    }

    /// A plan that deploys, or that skips its deploy as an installation without a builder does.
    fn plan(deploys: bool) -> Value {
        let mut ops = vec![
            json!({ "seq": 1, "op": "create_project", "subject": "shop" }),
            json!({ "seq": 2, "op": "create_resource", "subject": "shop" }),
        ];
        let mut skipped = vec![
            json!({ "op": "bind_domain", "subject": "generated", "reason": "edge_unavailable" }),
        ];
        if deploys {
            ops.push(json!({ "seq": 3, "op": "deploy", "subject": "shop" }));
        } else {
            skipped.push(
                json!({ "op": "deploy", "subject": "shop", "reason": "builder_unavailable" }),
            );
        }
        json!({ "operations": ops, "skipped": skipped, "findings": [], "blocked": false,
                "plan_hash": "0123456789abcdef", "next_actions": ["deploy-flow.create"] })
    }

    /// The create's answer for a new flow.
    fn created(flow: &str) -> (u16, Value) {
        (
            202,
            json!({ "flow": flow, "status": "applying", "poll": format!("/v1/deploy-flow/flows/{flow}") }),
        )
    }

    /// A flow that succeeded: with a deployment or none, an address or why there is none.
    fn ended(
        flow: &str,
        deployment: Option<&str>,
        address: Option<&str>,
        reason: Option<&str>,
    ) -> (u16, Value) {
        (
            200,
            json!({ "flow": flow, "status": "succeeded", "program": "prg_1", "steps": [],
                    "result": { "deployment": deployment, "address": address,
                                "address_reason": reason, "project": "shop",
                                "environment": "production" } }),
        )
    }

    /// `ever-one deploy …` on `platform` with a terminal or none, an answer to its question, and a
    /// pace: the exit code, standard output and standard error.
    async fn run_on(
        platform: &Platform,
        words: &[&str],
        terminal: bool,
        mut answer: &[u8],
        pace: Pace,
    ) -> (i32, String, String) {
        let args = args_of(words);
        let mut read = no_stdin;
        let ask = ask(
            &args,
            Stdin {
                terminal,
                read: &mut read,
            },
        )
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(
            platform,
            &args,
            &ask,
            &mut Io {
                out: &mut out,
                err: &mut err,
                terminal,
                answer: &mut answer,
            },
            pace,
        )
        .await;
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    /// Nobody reads the plan under `--yes`, so a plan that deploys nothing is refused there before
    /// anything is made (exit 1), saying why and how to go on; `--plan` says it plainly (exit 0).
    /// The control: a plan that deploys is created.
    #[tokio::test]
    async fn a_plan_that_deploys_nothing_is_refused_under_yes_before_anything_is_made() {
        let (platform, m) = mock(
            plan(false),
            created("dfl_new"),
            vec![ended("dfl_new", None, None, Some("builder_unavailable"))],
        )
        .await;
        let (code, out, err) =
            run_captured(&platform, &["fake:acme/shop", "--yes"], None, FAST).await;
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(
            err.contains("this plan would deploy nothing: builder_unavailable (this installation has no builder for a repository); nothing was created"),
            "{err}"
        );
        assert!(err.contains("`--allow-no-deploy`"), "{err}");
        assert!(
            out.contains("deploys    nothing: builder_unavailable"),
            "{out}"
        );
        assert_eq!(m.creates.load(Ordering::SeqCst), 0, "nothing was created");
        let (code, out, err) =
            run_captured(&platform, &["fake:acme/shop", "--plan"], None, FAST).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(
            out.contains("deploys    nothing: builder_unavailable (this installation has no builder for a repository); the flow makes the objects above and runs nothing"),
            "{out}"
        );
        assert_eq!(
            m.creates.load(Ordering::SeqCst),
            0,
            "--plan creates nothing"
        );

        let (platform, m) = mock(
            plan(true),
            created("dfl_new"),
            vec![ended(
                "dfl_new",
                Some("dep_1"),
                Some("https://shop.example.com"),
                None,
            )],
        )
        .await;
        let (code, out, err) =
            run_captured(&platform, &["fake:acme/shop", "--yes"], None, FAST).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(!out.contains("deploys    nothing"), "{out}");
        assert!(out.contains("deployed   https://shop.example.com"), "{out}");
        assert_eq!(m.creates.load(Ordering::SeqCst), 1, "the control: created");
    }

    /// With `--allow-no-deploy` the flow runs; the plan said nothing will be deployed and why, and
    /// the ending says nothing was, never "deployed" (exit 0: the flow did what its plan said).
    /// `--json` carries `"deploys": false` and `"deployed": false`.
    #[tokio::test]
    async fn a_flow_allowed_to_deploy_nothing_ends_saying_so_never_deployed() {
        let (platform, m) = mock(
            plan(false),
            created("dfl_new"),
            vec![ended("dfl_new", None, None, Some("builder_unavailable"))],
        )
        .await;
        let argv = ["fake:acme/shop", "--yes", "--allow-no-deploy"];
        let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(
            out.contains("deploys    nothing: builder_unavailable"),
            "{out}"
        );
        assert!(
            out.contains("created    nothing deployed: builder_unavailable (this installation has no builder for a repository)"),
            "{out}"
        );
        assert!(!out.contains("deployed   "), "{out}");
        assert_eq!(m.creates.load(Ordering::SeqCst), 1);
        let (code, out, err) =
            run_captured(&platform, &[&argv[..], &["--json"]].concat(), None, FAST).await;
        assert_eq!(code, 0, "{out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(
            (&doc["deploys"], &doc["deployed"]),
            (&json!(false), &json!(false)),
            "{doc}"
        );
    }

    /// A person who confirms on a terminal read the plan, which says nothing will be deployed; the
    /// question says it too, and the ending says nothing was (exit 0).
    #[tokio::test]
    async fn a_person_who_confirms_a_plan_that_deploys_nothing_is_told_so() {
        let (platform, m) = mock(
            plan(false),
            created("dfl_new"),
            vec![ended("dfl_new", None, None, Some("builder_unavailable"))],
        )
        .await;
        let pace = Pace {
            every: FAST,
            max: Duration::from_secs(60),
        };
        let (code, out, err) = run_on(&platform, &["fake:acme/shop"], true, b"y\n", pace).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(err.contains("; it deploys nothing)? [y/N]"), "{err}");
        assert!(
            out.contains("deploys    nothing: builder_unavailable"),
            "{out}"
        );
        assert!(
            out.contains("created    nothing deployed: builder_unavailable"),
            "{out}"
        );
        assert_eq!(m.creates.load(Ordering::SeqCst), 1);
    }

    /// A flow that deployed but has no address yet still says it deployed, with why there is no
    /// address; `--json`: `"deployed": true`.
    #[tokio::test]
    async fn a_flow_that_deployed_without_an_address_still_says_deployed() {
        let (platform, _) = mock(
            plan(true),
            created("dfl_new"),
            vec![ended(
                "dfl_new",
                Some("dep_1"),
                None,
                Some("edge_unavailable"),
            )],
        )
        .await;
        let (code, out, err) =
            run_captured(&platform, &["fake:acme/shop", "--yes"], None, FAST).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(
            out.contains("deployed   no address yet: edge_unavailable"),
            "{out}"
        );
        assert!(!out.contains("nothing deployed"), "{out}");
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--json"],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 0, "{out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(
            (&doc["deploys"], &doc["deployed"]),
            (&json!(true), &json!(true)),
            "{doc}"
        );
    }

    /// A `--key` that already made a flow for this same request (an earlier run of the command; the
    /// platform says `same_request`) answers that flow, the caller's own; the command follows it
    /// and creates nothing else, and under `--json` the document is that flow's. With `--no-wait`
    /// it says how to read it. The key is never printed.
    #[tokio::test]
    async fn a_key_that_already_made_this_requests_flow_follows_it() {
        const KEY: &str = "EVER-SENTINEL-H62-key-followed";
        let mismatch = key_used("dfl_old", true, "succeeded");
        let (platform, m) = mock(
            plan(true),
            mismatch.clone(),
            vec![ended(
                "dfl_old",
                Some("dep_1"),
                Some("https://shop.example.com"),
                None,
            )],
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--key", KEY],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(
            err.contains("this --key already made your flow dfl_old (succeeded) for this same request: nothing else was created; following it"),
            "{err}"
        );
        assert!(out.contains("following  dfl_old"), "{out}");
        assert!(out.contains("deployed   https://shop.example.com"), "{out}");
        for text in [&out, &err] {
            assert!(!text.contains(KEY), "{text}");
        }
        // Under `--json` too: the document's flow is the key's, said to be an earlier one.
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--key", KEY, "--json"],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 0, "{out}\n{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(doc["earlier"], json!(true), "{doc}");
        assert_eq!(doc["deployed"], json!(true), "{doc}");
        assert_eq!(doc["flow"]["flow"], "dfl_old", "{doc}");
        for text in [&out, &err] {
            assert!(!text.contains(KEY), "{text}");
        }
        assert!(
            m.reads.lock().unwrap().iter().all(|f| f == "dfl_old"),
            "only the key's flow is read"
        );

        let (platform, m) = mock(
            plan(true),
            mismatch,
            vec![ended("dfl_old", Some("dep_1"), None, None)],
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--key", KEY, "--no-wait"],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(
            err.contains("nothing else was created; read it with `ever-one call deploy-flow.get '{\"flow\":\"dfl_old\"}'`"),
            "{err}"
        );
        assert!(
            m.reads.lock().unwrap().is_empty(),
            "--no-wait follows nothing"
        );
    }

    /// The key's flow for this same request already ended failed. The command names it, says the
    /// request already failed and nothing else was created, and says to use another `--key` to try
    /// again: exit 2, never followed, and under `--json` `"deployed": false` with that flow's own
    /// status. The key is never printed.
    #[tokio::test]
    async fn a_key_whose_flow_for_this_request_failed_is_named_never_followed() {
        const KEY: &str = "EVER-SENTINEL-H62-key-failed";
        let (platform, m) = mock(
            plan(true),
            key_used("dfl_old", true, "failed"),
            vec![(
                200,
                json!({ "flow": "dfl_old", "status": "failed", "program": "prg_1",
                        "steps": [], "result": {} }),
            )],
        )
        .await;
        for json in [false, true] {
            let mut argv = vec!["fake:acme/shop", "--yes", "--key", KEY];
            if json {
                argv.push("--json");
            }
            let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
            assert_eq!(code, 2, "the request failed: {out}\n{err}");
            assert!(
                err.contains("this --key already made your flow dfl_old for this same request, and it ended failed: nothing else was created; use another --key to try again"),
                "{err}"
            );
            assert!(!out.contains("deployed   "), "{out}");
            if json {
                let doc: Value =
                    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
                assert_eq!(doc["deployed"], json!(false), "{doc}");
                assert_eq!(doc["flow"]["status"], "failed", "{doc}");
            }
            for text in [&out, &err] {
                assert!(!text.contains(KEY), "{text}");
            }
        }
        assert!(
            m.reads.lock().unwrap().is_empty(),
            "the failed flow is not followed"
        );
    }

    /// Once one create attempt went unanswered (a 5xx here), a later refusal that is not the key's
    /// answer (a gateway's 429, a key revoked meanwhile) cannot show that nothing was created: the
    /// run ends "the create was not answered" (exit 2), naming the flow that may exist, never
    /// "nothing was created". The control: the same refusal on the first attempt is a refusal (exit
    /// 1, nothing was created).
    #[tokio::test]
    async fn a_refusal_after_an_unanswered_create_never_says_nothing_was_created() {
        let down = (503, json!({ "detail": "down" }));
        for later in [
            (429, json!({ "detail": "too many requests" })),
            (
                401,
                json!({ "reason": "unauthenticated", "detail": "the key was revoked" }),
            ),
        ] {
            let (platform, m) = mock_with(
                plan(true),
                vec![down.clone(), later.clone()],
                vec![ended("dfl_new", Some("dep_1"), None, None)],
                None,
            )
            .await;
            let (got, out, err) = ends_by(
                &platform,
                &["fake:acme/shop", "--yes"],
                Pace {
                    every: FAST,
                    max: Duration::from_secs(60),
                },
            )
            .await;
            assert_eq!(got, Ending::CreateUnanswered, "{later:?}: {out}\n{err}");
            assert_eq!(got.code(), 2);
            assert!(
                err.contains("the flow dfl_new may have been created; read it with `ever-one call deploy-flow.get '{\"flow\":\"dfl_new\"}'`"),
                "{later:?}: {err}"
            );
            assert!(!err.contains("nothing was created"), "{later:?}: {err}");
            assert_eq!(m.creates.load(Ordering::SeqCst), 2, "{later:?}");
            assert!(m.reads.lock().unwrap().is_empty(), "nothing is followed");

            let (platform, _) = mock(plan(true), later.clone(), vec![]).await;
            let (got, _, err) = ends_by(
                &platform,
                &["fake:acme/shop", "--yes"],
                Pace {
                    every: FAST,
                    max: Duration::from_secs(60),
                },
            )
            .await;
            assert_eq!(got, Ending::Refused, "the control, {later:?}: {err}");
            assert!(err.contains("nothing was created"), "{err}");
        }
    }

    /// An older server's `409 idempotency_mismatch` says no `same_request`. The command cannot tell
    /// the key's flow answers this request, so it follows nothing: refused (exit 1), naming that
    /// flow, on the create path and on the blocked path, and under `--json` the document holds no
    /// `flow` and no `deployed`.
    #[tokio::test]
    async fn a_409_without_same_request_is_refused_and_never_followed() {
        const KEY: &str = "EVER-SENTINEL-H62-key-older";
        let older = (
            409,
            json!({ "reason": "idempotency_mismatch",
                    "detail": "you used this idempotency key for another request",
                    "flow": "dfl_old", "status": 409, "flow_status": "succeeded",
                    "poll": "/v1/deploy-flow/flows/dfl_old" }),
        );
        let mut blocked = plan(true);
        blocked["blocked"] = json!(true);
        blocked["findings"] = json!([{ "level": "blocker", "code": "name.taken",
            "subject": "shop", "fix": "choose another name" }]);
        for (path, planned) in [("create", plan(true)), ("blocked", blocked)] {
            let (platform, m) = mock(
                planned,
                older.clone(),
                vec![ended(
                    "dfl_old",
                    Some("dep_1"),
                    Some("https://shop.example.com"),
                    None,
                )],
            )
            .await;
            for extra in [&[][..], &["--json"][..]] {
                let argv = [&["fake:acme/shop", "--yes", "--key", KEY][..], extra].concat();
                let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
                assert_eq!(code, 1, "{path} {extra:?}: {out}\n{err}");
                assert!(
                    err.contains("this --key was used for another request: it answers your flow dfl_old (succeeded); nothing was created: use another --key"),
                    "{path} {extra:?}: {err}"
                );
                assert!(!out.contains("deployed   "), "{path}: {out}");
                if extra == ["--json"] {
                    let doc: Value =
                        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
                    assert!(
                        doc.get("flow").is_none() && doc.get("deployed").is_none(),
                        "{path}: {doc}"
                    );
                }
                for text in [&out, &err] {
                    assert!(!text.contains(KEY), "{text}");
                }
            }
            assert!(m.reads.lock().unwrap().is_empty(), "{path}: not followed");
        }
    }

    /// A flow that succeeded at `commit`.
    fn ended_at(flow: &str, commit: &str) -> (u16, Value) {
        let (code, mut view) = ended(flow, Some("dep_1"), Some("https://shop.example.com"), None);
        view["result"]["commit"] = json!(commit);
        (code, view)
    }

    /// A run whose `--key` already made this same request's flow follows that flow, which is what
    /// ran. When the branch moved since (this run detected another commit) or this run was given
    /// values again, the command says so after the ending (this run changed nothing; use another
    /// `--key`), and `--json` has `not_applied`: the two commits, and the values by name, never a
    /// value. The control: the same commit and no value, nothing said.
    #[tokio::test]
    async fn a_followed_earlier_flow_says_what_this_run_did_not_change() {
        const KEY: &str = "EVER-SENTINEL-H62-key-moved";
        const VALUE: &str = "EVER-SENTINEL-H62-value-moved";
        let var = format!("A={VALUE}");
        for json in [false, true] {
            let (platform, _) = mock_with(
                plan(true),
                vec![key_used("dfl_old", true, "succeeded")],
                vec![ended_at("dfl_old", "c1c1c1c1")],
                Some("c2c2c2c2"),
            )
            .await;
            let mut argv = vec!["fake:acme/shop", "--yes", "--key", KEY, "--var", &var];
            if json {
                argv.push("--json");
            }
            let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
            assert_eq!(code, 0, "the earlier flow deployed: {out}\n{err}");
            assert!(
                err.contains("this run changed nothing: the branch moved since your flow dfl_old ran commit c1c1c1c1, and this run detected c2c2c2c2; that flow is what ran: use another --key to deploy c2c2c2c2"),
                "{err}"
            );
            assert!(
                err.contains("this run changed nothing: the values given for A were not set; your flow dfl_old ran with the values its own run gave: use another --key to set them"),
                "{err}"
            );
            if json {
                let doc: Value =
                    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
                assert_eq!(
                    doc["not_applied"],
                    json!({ "commit": { "ran": "c1c1c1c1", "detected": "c2c2c2c2" },
                            "values": ["A"] }),
                    "{doc}"
                );
            }
            for text in [&out, &err] {
                assert!(!text.contains(VALUE) && !text.contains(KEY), "{text}");
            }
        }
        // Under `--no-wait` the earlier flow is not read: the values are said.
        let (platform, _) = mock_with(
            plan(true),
            vec![key_used("dfl_old", true, "succeeded")],
            vec![ended_at("dfl_old", "c1c1c1c1")],
            Some("c2c2c2c2"),
        )
        .await;
        let argv = [
            "fake:acme/shop",
            "--yes",
            "--key",
            KEY,
            "--var",
            &var,
            "--no-wait",
        ];
        let (code, _, err) = run_captured(&platform, &argv, None, FAST).await;
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("the values given for A were not set"), "{err}");
        // The control: the same commit, no value given again.
        let (platform, _) = mock_with(
            plan(true),
            vec![key_used("dfl_old", true, "succeeded")],
            vec![ended_at("dfl_old", "c1c1c1c1")],
            Some("c1c1c1c1"),
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--key", KEY, "--json"],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(!err.contains("this run changed nothing"), "{err}");
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert!(doc.get("not_applied").is_none(), "{doc}");
    }

    /// What this run asked that the `--key`'s earlier flow did not take is said also when following
    /// that flow stops short, from the last view read (the branch moved since it ran, and a value
    /// was given again), after the ending; and when that flow had already ended failed, the values
    /// (the flow is not read then).
    #[tokio::test]
    async fn a_follow_cut_short_or_a_failed_earlier_flow_says_what_this_run_did_not_change() {
        const VALUE: &str = "EVER-SENTINEL-H62-value-n4";
        let var = format!("A={VALUE}");
        let applying = (
            200,
            json!({ "flow": "dfl_old", "status": "applying", "program": "prg_9", "steps": [],
                    "plan": { "source": { "commit": "c1c1c1c1" } } }),
        );
        for json in [false, true] {
            let (platform, _) = mock_with(
                plan(true),
                vec![key_used("dfl_old", true, "applying")],
                vec![applying.clone(), (404, json!({ "detail": "not found" }))],
                Some("c2c2c2c2"),
            )
            .await;
            let mut argv = vec!["fake:acme/shop", "--yes", "--key", "key-n4", "--var", &var];
            if json {
                argv.push("--json");
            }
            let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
            assert_eq!(code, 2, "the follow stopped short: {out}\n{err}");
            let stopped = err
                .find("the flow dfl_old may still be running")
                .unwrap_or_else(|| panic!("{err}"));
            let moved = err
                .find("this run changed nothing: the branch moved since your flow dfl_old ran commit c1c1c1c1, and this run detected c2c2c2c2")
                .unwrap_or_else(|| panic!("{err}"));
            assert!(stopped < moved, "said after the ending: {err}");
            assert!(
                err.contains("this run changed nothing: the values given for A were not set"),
                "{err}"
            );
            if json {
                let doc: Value =
                    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
                assert_eq!(
                    doc["not_applied"],
                    json!({ "commit": { "ran": "c1c1c1c1", "detected": "c2c2c2c2" },
                            "values": ["A"] }),
                    "{doc}"
                );
            }
            for text in [&out, &err] {
                assert!(!text.contains(VALUE), "{text}");
            }
        }
        // The earlier flow had already failed: named, never followed, and the values said.
        let (platform, m) = mock_with(
            plan(true),
            vec![key_used("dfl_old", true, "failed")],
            vec![ended_at("dfl_old", "c1c1c1c1")],
            Some("c2c2c2c2"),
        )
        .await;
        let argv = [
            "fake:acme/shop",
            "--yes",
            "--key",
            "key-n4",
            "--var",
            &var,
            "--json",
        ];
        let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
        assert_eq!(code, 2, "{out}\n{err}");
        assert!(err.contains("and it ended failed"), "{err}");
        assert!(
            err.contains("this run changed nothing: the values given for A were not set"),
            "{err}"
        );
        let doc: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        assert_eq!(doc["not_applied"], json!({ "values": ["A"] }), "{doc}");
        assert!(m.reads.lock().unwrap().is_empty(), "not read, not followed");
        for text in [&out, &err] {
            assert!(!text.contains(VALUE), "{text}");
        }
    }

    /// The create's answer when the key already made `flow`, whose status is `status`, for this
    /// same request or another one (the platform says which).
    fn key_used(flow: &str, same: bool, status: &str) -> (u16, Value) {
        (
            409,
            json!({ "reason": "idempotency_mismatch",
                    "detail": "you used this idempotency key for another request",
                    "flow": flow, "status": 409, "flow_status": status, "same_request": same,
                    "poll": format!("/v1/deploy-flow/flows/{flow}") }),
        )
    }

    /// A `--key` whose flow answers another request (another repository here; the platform says
    /// `same_request: false`) is never followed: the command names that flow, says the key was used
    /// for another request and nothing was created, and exits 1, with `--no-wait` and under
    /// `--json` too (no `deployed`, no other flow's result). The same on the blocked path: a
    /// blocked run never ends 0 because an earlier flow of its key succeeded.
    #[tokio::test]
    async fn a_key_used_for_another_request_is_refused_and_nothing_is_followed() {
        const KEY: &str = "EVER-SENTINEL-H62-key-other";
        let shop = ended(
            "dfl_shop",
            Some("dep_1"),
            Some("https://shop.example.com"),
            None,
        );
        let mut blocked = plan(true);
        blocked["blocked"] = json!(true);
        blocked["findings"] = json!([{ "level": "blocker", "code": "name.taken",
            "subject": "blog", "fix": "choose another name" }]);
        for (path, planned) in [("create", plan(true)), ("blocked", blocked)] {
            let (platform, m) = mock(
                planned,
                key_used("dfl_shop", false, "succeeded"),
                vec![shop.clone()],
            )
            .await;
            for extra in [&[][..], &["--no-wait"][..], &["--json"][..]] {
                let argv = [&["fake:acme/blog", "--yes", "--key", KEY][..], extra].concat();
                let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
                assert_eq!(code, 1, "{path} {extra:?}: {out}\n{err}");
                assert!(
                    err.contains("this --key was used for another request: it answers your flow dfl_shop (succeeded); nothing was created: use another --key"),
                    "{path} {extra:?}: {err}"
                );
                assert!(!out.contains("deployed   "), "{path} {extra:?}: {out}");
                assert!(!out.contains("following  "), "{path} {extra:?}: {out}");
                if extra == ["--json"] {
                    let doc: Value =
                        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
                    assert!(
                        doc.get("deployed").is_none() && doc.get("flow").is_none(),
                        "{path}: no other flow's result: {doc}"
                    );
                }
                for text in [&out, &err] {
                    assert!(!text.contains(KEY), "{text}");
                }
            }
            assert!(
                m.reads.lock().unwrap().is_empty(),
                "{path}: nothing is followed"
            );
        }
    }

    /// The second run of a command is blocked by what its first run made (`name.taken`), and its
    /// `--key` answers that first run's flow: asked with a create that names no plan hash and sends
    /// no value (such a create can never make anything), then followed (exit 0). Without a key, or
    /// under `--plan`, nothing is sent; when the key made nothing (the platform refuses the create,
    /// 400) the run stays blocked (exit 1), following nothing.
    #[tokio::test]
    async fn a_blocked_second_run_follows_the_flow_its_key_made() {
        const KEY: &str = "EVER-SENTINEL-H62-key-blocked";
        const VALUE: &str = "EVER-SENTINEL-H62-value-blocked";
        let mut blocked = plan(true);
        blocked["blocked"] = json!(true);
        blocked["findings"] = json!([{ "level": "blocker", "code": "name.taken",
            "subject": "shop", "fix": "choose another name" }]);
        let first = ended(
            "dfl_old",
            Some("dep_1"),
            Some("https://shop.example.com"),
            None,
        );
        let (platform, m) = mock(
            blocked.clone(),
            key_used("dfl_old", true, "succeeded"),
            vec![first.clone()],
        )
        .await;
        let var = format!("A={VALUE}");
        let argv = [
            "fake:acme/shop",
            "--yes",
            "--key",
            KEY,
            "--var",
            var.as_str(),
        ];
        let (code, out, err) = run_captured(&platform, &argv, None, FAST).await;
        assert_eq!(code, 0, "{out}\n{err}");
        assert!(
            err.contains("this --key already made your flow dfl_old (succeeded) for this same request: nothing else was created; following it"),
            "{err}"
        );
        assert!(
            out.contains("blocker  name.taken shop"),
            "the plan is shown: {out}"
        );
        assert!(out.contains("deployed   https://shop.example.com"), "{out}");
        let bodies = m.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert!(
            bodies[0].get("plan_hash").is_none() && bodies[0].get("values").is_none(),
            "no plan hash, no value: {bodies:?}"
        );
        assert!(!bodies[0].to_string().contains(VALUE), "{bodies:?}");
        for argv in [
            &["fake:acme/shop", "--yes"][..],
            &["fake:acme/shop", "--plan", "--key", KEY][..],
        ] {
            let (code, _, err) = run_captured(&platform, argv, None, FAST).await;
            assert_eq!(code, 1, "{argv:?}: {err}");
            assert!(err.contains("blocked: nothing was created"), "{err}");
        }
        assert_eq!(m.creates.load(Ordering::SeqCst), 1, "nothing more was sent");

        let refused = (
            400,
            json!({ "reason": "invalid_input", "detail": "`plan_hash` is required" }),
        );
        let (platform, m) = mock(blocked, refused, vec![first]).await;
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--key", KEY],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 1, "{out}\n{err}");
        assert!(err.contains("blocked: nothing was created"), "{err}");
        assert!(m.reads.lock().unwrap().is_empty(), "nothing is followed");
    }

    /// When following stops short of the end (reads that keep failing, a refusal, the time limit),
    /// the command says the flow may still be running, names it, and says how to read and cancel
    /// it; under `--json` the flow's id is printed (on standard error) as soon as the create
    /// answers.
    #[tokio::test]
    async fn a_follow_that_stops_says_the_flow_may_still_run_and_how_to_cancel_it() {
        let applying = (
            200,
            json!({ "flow": "dfl_new", "status": "applying", "program": "prg_9", "steps": [] }),
        );
        let (platform, _) = mock(
            plan(true),
            created("dfl_new"),
            vec![applying.clone(), (503, json!({ "detail": "down" }))],
        )
        .await;
        let (code, out, err) = run_captured(
            &platform,
            &["fake:acme/shop", "--yes", "--json"],
            None,
            FAST,
        )
        .await;
        assert_eq!(code, 2, "{out}\n{err}");
        assert!(err.starts_with("started    dfl_new\n"), "{err}");
        for part in [
            "the flow dfl_new may still be running",
            "read it with `ever-one call deploy-flow.get '{\"flow\":\"dfl_new\"}'`",
            "cancel it with `ever-one programs cancel prg_9`",
        ] {
            assert!(err.contains(part), "{part}: {err}");
        }

        let (platform, _) = mock(
            plan(true),
            created("dfl_new"),
            vec![(404, json!({ "detail": "not found" }))],
        )
        .await;
        let (code, out, err) =
            run_captured(&platform, &["fake:acme/shop", "--yes"], None, FAST).await;
        // A follow refused after the create exits 2 (a flow exists); exit 1 would say nothing was
        // created.
        assert_eq!(code, 2, "{out}\n{err}");
        assert!(out.contains("following  dfl_new"), "{out}");
        assert!(
            err.contains("the flow dfl_new may still be running")
                && err.contains("the `program` its view names"),
            "{err}"
        );

        let (platform, _) = mock(plan(true), created("dfl_new"), vec![applying]).await;
        let pace = Pace {
            every: FAST,
            max: Duration::ZERO,
        };
        let (code, out, err) =
            run_on(&platform, &["fake:acme/shop", "--yes"], false, b"", pace).await;
        assert_eq!(code, 2, "{out}\n{err}");
        assert!(
            err.contains("the flow is still applying")
                && err.contains("cancel it with `ever-one programs cancel prg_9`"),
            "{err}"
        );
    }

    /// Every way `ever-one deploy <repository>` ends, against its exit code. 0: the flow did what
    /// its plan said (`--plan` and `--no-wait` stop earlier). 1: nothing was created by this run,
    /// so a script may run it again with a new key. 2: a flow exists (or may) and did not end
    /// deployed, or could not be followed to its end; and the command line refused, as every
    /// command of `ever-one`.
    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "one case per ending")]
    async fn every_ending_has_its_exit_code() {
        const FOLLOW: Duration = Duration::from_secs(60);
        let applying = (
            200,
            json!({ "flow": "dfl_new", "status": "applying", "program": "prg_9", "steps": [] }),
        );
        let deployed = ended(
            "dfl_new",
            Some("dep_1"),
            Some("https://shop.example.com"),
            None,
        );
        let ending = |status: &str| {
            (
                200,
                json!({ "flow": "dfl_new", "status": status, "steps": [], "result": {} }),
            )
        };
        let mut blocked = plan(true);
        blocked["blocked"] = json!(true);
        blocked["findings"] = json!([{ "level": "blocker", "code": "name.taken",
            "subject": "shop", "fix": "choose another name" }]);
        let mut down = plan(true);
        down["__status"] = json!(503);
        let changed = (
            409,
            json!({ "reason": "plan_changed", "detail": "the plan changed" }),
        );
        // Each case: how it ends, and the exit code it must have, written out.
        let cases: Vec<EndingCase> = vec![
            (
                "deployed",
                Ending::Deployed,
                plan(true),
                created("dfl_new"),
                vec![deployed.clone()],
                &["--yes"][..],
                FOLLOW,
                0,
            ),
            (
                "created, nothing deployed",
                Ending::NothingDeployed,
                plan(false),
                created("dfl_new"),
                vec![ended("dfl_new", None, None, Some("builder_unavailable"))],
                &["--yes", "--allow-no-deploy"][..],
                FOLLOW,
                0,
            ),
            (
                "planned",
                Ending::Planned,
                plan(true),
                created("dfl_new"),
                vec![deployed.clone()],
                &["--plan"][..],
                FOLLOW,
                0,
            ),
            (
                "started",
                Ending::Started,
                plan(true),
                created("dfl_new"),
                vec![applying.clone()],
                &["--yes", "--no-wait"][..],
                FOLLOW,
                0,
            ),
            (
                "blocked",
                Ending::Blocked,
                blocked,
                created("dfl_new"),
                vec![deployed.clone()],
                &["--yes"][..],
                FOLLOW,
                1,
            ),
            (
                "not confirmed",
                Ending::NotConfirmed,
                plan(true),
                created("dfl_new"),
                vec![deployed.clone()],
                &[][..],
                FOLLOW,
                1,
            ),
            (
                "deploys nothing under --yes",
                Ending::DeploysNothing,
                plan(false),
                created("dfl_new"),
                vec![deployed.clone()],
                &["--yes"][..],
                FOLLOW,
                1,
            ),
            (
                "the plan changed",
                Ending::PlanChanged,
                plan(true),
                changed,
                vec![deployed.clone()],
                &["--yes"][..],
                FOLLOW,
                1,
            ),
            (
                "the key for another request",
                Ending::KeyUsedElsewhere,
                plan(true),
                key_used("dfl_old", false, "succeeded"),
                vec![deployed.clone()],
                &["--yes", "--key", "k"][..],
                FOLLOW,
                1,
            ),
            (
                "the platform fails before the create",
                Ending::Refused,
                down,
                created("dfl_new"),
                vec![deployed.clone()],
                &["--yes"][..],
                FOLLOW,
                1,
            ),
            (
                "the flow failed",
                Ending::FlowFailed,
                plan(true),
                created("dfl_new"),
                vec![ending("failed")],
                &["--yes"][..],
                FOLLOW,
                2,
            ),
            (
                "the flow was canceled",
                Ending::FlowFailed,
                plan(true),
                created("dfl_new"),
                vec![ending("canceled")],
                &["--yes"][..],
                FOLLOW,
                2,
            ),
            (
                "the key's flow for this request failed",
                Ending::FlowFailed,
                plan(true),
                key_used("dfl_new", true, "failed"),
                vec![ending("failed")],
                &["--yes", "--key", "k"][..],
                FOLLOW,
                2,
            ),
            (
                "the follow refused",
                Ending::NotFollowed,
                plan(true),
                created("dfl_new"),
                vec![(404, json!({ "detail": "not found" }))],
                &["--yes"][..],
                FOLLOW,
                2,
            ),
            (
                "the follow failing",
                Ending::NotFollowed,
                plan(true),
                created("dfl_new"),
                vec![(503, json!({ "detail": "down" }))],
                &["--yes"][..],
                FOLLOW,
                2,
            ),
            (
                "the time limit",
                Ending::NotFollowed,
                plan(true),
                created("dfl_new"),
                vec![applying],
                &["--yes"][..],
                Duration::ZERO,
                2,
            ),
            (
                "the create not answered",
                Ending::CreateUnanswered,
                plan(true),
                (503, json!({ "detail": "down" })),
                vec![deployed],
                &["--yes"][..],
                FOLLOW,
                2,
            ),
        ];
        let mut seen = vec![Ending::Usage];
        for (name, expected, planned, create, views, extra, max, code) in cases {
            let (platform, _) = mock(planned, create, views).await;
            let argv = [&["fake:acme/shop"][..], extra].concat();
            let (got, out, err) = ends_by(&platform, &argv, Pace { every: FAST, max }).await;
            assert_eq!(got, expected, "{name}: {out}\n{err}");
            assert_eq!(got.code(), code, "{name}");
            seen.push(expected);
        }
        assert!(
            ENDINGS.iter().all(|(ending, _, _)| seen.contains(ending)),
            "every ending has its case: {seen:?}"
        );
        // The command line refused: by the parser, and by the command's own reading of it.
        assert_eq!(
            parsed(&["fake:acme/shop", "--no-such-flag"])
                .unwrap_err()
                .exit_code(),
            Ending::Usage.code(),
            "a command line the parser refuses"
        );
        assert_eq!(Ending::Usage.code(), 2);
        let (platform, _) = mock(plan(true), created("dfl_new"), vec![]).await;
        let (got, _, err) =
            run_captured(&platform, &["fake:acme/shop", "--var", "A"], None, FAST).await;
        assert_eq!(got, 2, "a `--var` that is not NAME=value: {err}");
    }

    /// One case of `every_ending_has_its_exit_code`: its name, the ending expected, the plan,
    /// the create's answer and the flow's views the mock platform gives, the flags, how long the
    /// command follows, and the exit code written out.
    type EndingCase<'a> = (
        &'a str,
        Ending,
        Value,
        (u16, Value),
        Vec<(u16, Value)>,
        &'a [&'a str],
        Duration,
        i32,
    );

    /// `ever-one deploy …` on `platform` with no terminal, at `pace`: how it ended, standard
    /// output and standard error.
    async fn ends_by(platform: &Platform, words: &[&str], pace: Pace) -> (Ending, String, String) {
        let args = args_of(words);
        let mut read = no_stdin;
        let ask = ask(
            &args,
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut answer: &[u8] = b"";
        let ending = run_to_its_end(
            platform,
            &args,
            &ask,
            &mut Io {
                out: &mut out,
                err: &mut err,
                terminal: false,
                answer: &mut answer,
            },
            pace,
        )
        .await;
        (
            ending,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    /// The exit codes are one list, [`ENDINGS`], which the help prints and
    /// `docs/platform/deploy-from-git.md`'s table repeats, row for row.
    #[test]
    fn the_exit_codes_are_one_list_in_the_command_its_help_and_the_docs() {
        use clap::CommandFactory as _;
        const DOCS: &str = include_str!("../../../docs/platform/deploy-from-git.md");
        let section = DOCS
            .split("### Exit codes")
            .nth(1)
            .expect("the docs have an exit codes section");
        let table: Vec<&str> = section
            .lines()
            .skip_while(|line| !line.starts_with("| Code"))
            .skip(2)
            .take_while(|line| line.starts_with('|'))
            .collect();
        let listed: Vec<String> = ENDINGS
            .iter()
            .map(|(_, code, means)| format!("| {code} | {means} |"))
            .collect();
        assert_eq!(table, listed, "the docs' table is ENDINGS");
        let mut cli = crate::Cli::command();
        let help = cli
            .find_subcommand_mut("deploy")
            .expect("deploy is a command")
            .render_long_help()
            .to_string();
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        for (_, code, means) in ENDINGS {
            assert!(
                flat(&help).contains(&flat(&format!("{code}  {means}"))),
                "the help says {code} {means}: {help}"
            );
        }
    }

    /// The parser's own refusal repeats no argument given: a mis-split `--var NAME value` (the
    /// value an argument of its own), a value a flag refuses, an unknown flag. The control: clap's
    /// own message shows it. This command's flag names are still named.
    #[test]
    fn the_parsers_refusal_repeats_no_argument() {
        const SECRET: &str = "EVER-SENTINEL-H62-parse";
        let unknown = format!("--{SECRET}");
        for argv in [
            vec!["fake:acme/shop", "--var", "TOKEN", SECRET],
            vec!["fake:acme/shop", "--port", SECRET],
            vec!["fake:acme/shop", unknown.as_str()],
        ] {
            let Err(e) = parsed(&argv) else {
                panic!("{argv:?} is refused");
            };
            assert!(e.to_string().contains(SECRET), "the control: {e}");
            let said = usage_error(&e);
            assert!(!said.contains(SECRET), "{argv:?}: {said}");
            assert!(said.contains("ever-one deploy --help"), "{said}");
        }
        let e = parsed(&["fake:acme/shop", "--port", SECRET]).unwrap_err();
        assert!(usage_error(&e).contains("--port"), "{}", usage_error(&e));
        let e = parsed(&["fake:acme/shop", "--var", "TOKEN", SECRET]).unwrap_err();
        assert!(
            usage_error(&e).contains("`--var NAME=value`"),
            "{}",
            usage_error(&e)
        );
    }

    /// Standard input that never ends; counts what it gave.
    struct Endless(u64);

    impl std::io::Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'x');
            self.0 += buf.len() as u64;
            Ok(buf.len())
        }
    }

    /// Standard input is read only for a `NAME=-`, never under `--plan` (which sends no value), and
    /// at most the platform's longest value and a line end: a longer value is refused without
    /// showing it, and the input is never read past the cap. The control: a value of exactly the
    /// cap is taken.
    #[test]
    fn standard_input_is_read_only_for_a_value_and_within_the_cap() {
        let mut read = || -> std::io::Result<String> { panic!("--plan reads no standard input") };
        let got = ask(
            &args_of(&["fake:acme/shop", "--var", "TOKEN=-", "--plan"]),
            Stdin {
                terminal: true,
                read: &mut read,
            },
        )
        .unwrap();
        assert!(got.values.is_empty());
        assert_eq!(
            got.choices["variables"]["TOKEN"], "given",
            "the plan still knows it"
        );
        let mut read = || -> std::io::Result<String> { panic!("no `NAME=-`, no read") };
        ask(
            &args_of(&["fake:acme/shop", "--var", "A=b"]),
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap();

        let mut endless = Endless(0);
        let text = read_capped(&mut endless).unwrap();
        assert_eq!(text.len() as u64, READ_MAX);
        assert_eq!(endless.0, READ_MAX, "never read past the cap");

        let long = format!("EVER-SENTINEL-H62-long{}", "x".repeat(VALUE_MAX));
        let mut read = || read_capped(long.as_bytes());
        let why = ask(
            &args_of(&["fake:acme/shop", "--var", "TOKEN=-"]),
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap_err();
        assert!(why.contains("longer than the platform takes"), "{why}");
        assert!(!why.contains("EVER-SENTINEL"), "{why}");
        let edge = format!("{}\r\n", "x".repeat(VALUE_MAX));
        let mut read = || read_capped(edge.as_bytes());
        let got = ask(
            &args_of(&["fake:acme/shop", "--var", "TOKEN=-"]),
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap();
        assert_eq!(got.values["TOKEN"].len(), VALUE_MAX, "the control");
    }

    /// The platform's debug print shows its address without a user, a password, a query or a
    /// fragment, and never the key. The control: the host and path show.
    #[test]
    fn the_platforms_debug_print_shows_no_credential() {
        let platform = Platform::new(
            "https://user:EVER-SENTINEL-H62-pw@one.example.com/base?token=EVER-SENTINEL-H62-q#EVER-SENTINEL-H62-f",
            "EVER-SENTINEL-H62-key".into(),
        )
        .unwrap();
        let shown = format!("{platform:?}");
        assert!(
            !shown.contains("EVER-SENTINEL") && !shown.contains("user"),
            "{shown}"
        );
        assert!(
            shown.contains("one.example.com/base"),
            "the control: {shown}"
        );
    }

    fn no_stdin() -> std::io::Result<String> {
        Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
    }

    /// `ever-one deploy …` as clap and [`mode`] take it: what it routes to, or the refusal.
    fn routed(argv: &[&str]) -> Result<Mode, String> {
        mode(&parsed(argv).map_err(|e| e.to_string())?)
    }

    /// `<repository>` and `--dir` are one exclusive group, one of them required; the flags of each
    /// belong to it (`--resource` goes with `--dir`, `--plan` with a repository).
    #[test]
    fn a_repository_and_a_folder_are_one_exclusive_group() {
        let repo = parsed(&["fake:acme/shop", "--plan", "--project", "shop"]).unwrap();
        assert_eq!(repo.repository.as_deref(), Some("fake:acme/shop"));
        assert!(repo.plan && repo.dir.is_none());
        assert!(matches!(mode(&repo), Ok(Mode::Flow)));
        let dir = parsed(&["--dir", ".", "--resource", "res_1", "--dry-run"]).unwrap();
        assert!(dir.dir.is_some() && dir.repository.is_none() && dir.dry_run);
        let Ok(Mode::Folder(folder)) = mode(&dir) else {
            panic!("--dir is the folder deploy: {:?}", mode(&dir));
        };
        assert_eq!(folder.resource, "res_1");
        assert!(folder.dry_run);
        for refused in [
            &["fake:acme/shop", "--dir", ".", "--resource", "res_1"][..],
            &["fake:acme/shop", "--dir", "."][..],
            &[][..],
            &["--dir", "."][..],
            &["fake:acme/shop", "--resource", "res_1"][..],
            &["--dir", ".", "--resource", "res_1", "--plan"][..],
            &["--dir", ".", "--resource", "res_1", "--var", "A=b"][..],
        ] {
            assert!(routed(refused).is_err(), "{refused:?} is refused");
        }
    }

    /// The merge with spec 031 (H10): `ever-one deploy res_…` (or `--resource`, or `--project`
    /// alone for a Zero project) is still a resource's pipeline with its own flags, and `deploy
    /// res_… --dir` still a folder; a repository goes to the deploy flow. No form takes another's
    /// flags: a resource is never planned as a repository, nor a repository built as a resource.
    #[test]
    fn a_resource_goes_to_its_pipeline_and_a_repository_to_the_flow() {
        let Ok(Mode::Pipeline(p)) = routed(&[
            "res_1",
            "--commit",
            "abc123",
            "--force-rebuild",
            "--no-cache",
            "--note",
            "hi",
            "--follow",
        ]) else {
            panic!("a resource is deployed through its pipeline");
        };
        assert_eq!(p.resource.as_deref(), Some("res_1"));
        assert_eq!(p.commit.as_deref(), Some("abc123"));
        assert!(p.force_rebuild && p.no_cache && p.follow && !p.wait);
        assert_eq!(p.note.as_deref(), Some("hi"));
        assert!(p.project.is_none() && p.image.is_none() && p.release.is_none());
        let Ok(Mode::Pipeline(p)) = routed(&["--resource", "res_1", "--image", "reg/x@sha256:1"])
        else {
            panic!("--resource is the same resource");
        };
        assert_eq!(p.resource.as_deref(), Some("res_1"));
        assert_eq!(p.image.as_deref(), Some("reg/x@sha256:1"));
        let Ok(Mode::Pipeline(p)) =
            routed(&["--project", "shop", "--env", "staging", "--ref", "main"])
        else {
            panic!("--project alone is a Zero project");
        };
        assert_eq!(
            (
                p.resource,
                p.project.as_deref(),
                p.env.as_deref(),
                p.git_ref.as_deref()
            ),
            (None, Some("shop"), Some("staging"), Some("main"))
        );
        let Ok(Mode::Folder(folder)) = routed(&["res_1", "--dir", ".", "--include-dotenv"]) else {
            panic!("a resource with --dir is the folder deploy");
        };
        assert!(folder.resource == "res_1" && folder.include_dotenv);
        for flow in [
            &["fake:acme/shop"][..],
            &[
                "https://git.example.com/acme/shop",
                "--project",
                "shop",
                "--env",
                "staging",
            ][..],
            &[
                "registry.example.com/acme/app@sha256:0123",
                "--port",
                "8080",
            ][..],
            &["web:1.27"][..],
            &["res_1/x"][..],
        ] {
            assert!(
                matches!(routed(flow), Ok(Mode::Flow)),
                "{flow:?} is the flow"
            );
        }
        for refused in [
            &["res_1", "--plan"][..],
            &["res_1", "--var", "A=b"][..],
            &["res_1", "--project", "shop"][..],
            &["--resource", "res_1", "--yes"][..],
            &["--project", "shop", "--plan"][..],
            &["fake:acme/shop", "--commit", "abc"][..],
            &["fake:acme/shop", "--wait"][..],
            &["fake:acme/shop", "--image", "reg/x@sha256:1"][..],
            &["res_1", "--commit", "a", "--image", "b"][..],
            &["res_1", "--dir", ".", "--wait"][..],
            &["fake:acme/shop", "--plan", "--follow"][..],
        ] {
            assert!(routed(refused).is_err(), "{refused:?} is refused");
        }
    }

    /// `--var NAME=value` gives a value (also for a variable the plan would leave to the app's own
    /// default), `--generate` asks for a generated one, and the flags map to the plan's input: the
    /// same choices REST and MCP take.
    #[test]
    fn the_flags_are_the_plans_input() {
        let args = args_of(&[
            "fake:acme/shop",
            "--ref",
            "v1",
            "--root",
            "web",
            "--port",
            "8080",
            "--target",
            "tgt_1",
            "--builder",
            "static",
            "--project",
            "shop",
            "--env",
            "staging",
            "--name",
            "web",
            "--database",
            "none",
            "--domain",
            "shop.example.com",
            "--no-push",
            "--var",
            "NODE_ENV=production",
            "--var",
            "EMPTY=",
            "--generate",
            "SESSION_SECRET",
        ]);
        let mut read = no_stdin;
        let got = ask(
            &args,
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(got.detect),
            json!({ "repository": "fake:acme/shop", "ref": "v1", "root": "web", "port": 8080,
                    "target": "tgt_1", "builder": "static", "surface": "cli" })
        );
        assert_eq!(
            serde_json::Value::Object(got.choices),
            json!({ "project": "shop", "environment": "staging", "name": "web",
                    "database": "none", "domain": "shop.example.com", "push": false,
                    "variables": { "NODE_ENV": "given", "EMPTY": "given",
                                   "SESSION_SECRET": "generated" } })
        );
        assert_eq!(got.values["NODE_ENV"], "production");
        assert_eq!(got.values["EMPTY"], "");
        assert_eq!(got.key.len(), 26, "a fresh ULID");
    }

    /// `NAME=-` reads the value from piped standard input (its line end dropped), never from a
    /// terminal (it would show), and only once.
    #[test]
    fn a_value_is_read_from_piped_standard_input_only() {
        let args = args_of(&["fake:acme/shop", "--var", "TOKEN=-"]);
        let mut read = || Ok("s3cr3t-from-a-pipe\r\n".to_owned());
        let got = ask(
            &args,
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap();
        assert_eq!(got.values["TOKEN"], "s3cr3t-from-a-pipe");
        let mut read = || -> std::io::Result<String> { panic!("a terminal is never read") };
        let why = ask(
            &args,
            Stdin {
                terminal: true,
                read: &mut read,
            },
        )
        .unwrap_err();
        assert!(why.contains("pipe it in"), "{why}");
        let twice = args_of(&["fake:acme/shop", "--var", "A=-", "--var", "B=-"]);
        let mut read = no_stdin;
        assert!(
            ask(
                &twice,
                Stdin {
                    terminal: false,
                    read: &mut read,
                },
            )
            .is_err()
        );
    }

    /// Secrets on the command line: no error shows a value or the key, and the arguments' and the
    /// request's `Debug` show names only.
    #[test]
    fn no_value_or_key_is_shown_by_an_error_or_a_debug_print() {
        const SECRET: &str = "EVER-SENTINEL-H62-cli";
        let mut read = no_stdin;
        for argv in [
            vec!["r", "--var", "1BAD=EVER-SENTINEL-H62-cli"],
            vec!["r", "--var", "EVER-SENTINEL-H62-cli"],
            vec!["r", "--var", "A=EVER-SENTINEL-H62-cli", "--var", "A=x"],
            vec!["r", "--key", "EVER-SENTINEL-H62-cli with spaces"],
            vec!["r", "--var", "A=EVER-SENTINEL-H62-cli", "--generate", "A"],
        ] {
            let why = ask(
                &args_of(&argv),
                Stdin {
                    terminal: false,
                    read: &mut read,
                },
            )
            .unwrap_err();
            assert!(!why.contains(SECRET), "{argv:?}: {why}");
        }
        let args = args_of(&[
            "r",
            "--var",
            "A=EVER-SENTINEL-H62-cli",
            "--key",
            "EVER-SENTINEL-H62-cli",
        ]);
        assert!(!format!("{args:?}").contains(SECRET), "{args:?}");
        let got = ask(
            &args,
            Stdin {
                terminal: false,
                read: &mut read,
            },
        )
        .unwrap();
        assert!(!format!("{got:?}").contains(SECRET), "{got:?}");
        assert_eq!(got.key, SECRET, "the control: the key is sent");
        assert_eq!(got.values["A"], SECRET, "the control: the value is sent");
    }

    /// A folder is read through the detection's budget. A 20 MiB manifest is skipped with a finding
    /// and never read (the bytes read stay under one file's cap); the small file beside it is read
    /// (the control).
    #[tokio::test]
    async fn a_large_file_in_a_folder_is_skipped_with_a_finding_never_read() {
        let dir = std::env::temp_dir().join(format!("h62-dir-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = vec![b' '; 20 * 1024 * 1024];
        std::fs::write(dir.join("package.json"), &big).unwrap();
        std::fs::write(dir.join("requirements.txt"), "example-lib==1.0\n").unwrap();
        let got = super::detect_dir(&dir).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let codes: Vec<&str> = got["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["code"].as_str())
            .collect();
        assert!(codes.contains(&"detect.manifest_unreadable"), "{got}");
        assert_eq!(got["read"]["skipped"], json!(["package.json"]), "{got}");
        assert!(
            got["read"]["bytes"].as_u64().unwrap() < 256 * 1024,
            "never read whole: {got}"
        );
        assert!(
            got["read"]["files"].as_u64().unwrap() >= 1,
            "the control: {got}"
        );
        let lines = super::detection_lines(&got).join("\n");
        assert!(lines.contains("skipped    package.json"), "{lines}");
    }
}
