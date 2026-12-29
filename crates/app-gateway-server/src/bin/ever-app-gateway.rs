//! `ever-app-gateway`: the server form of the app gateway (spec 088).
//!
//! - `serve`: one gateway, its store, its sealing keys and the front listener. It writes one line
//!   `{"ready":true,…}` on standard output when it serves (decision 11), and drains on `SIGTERM`, on Ctrl-C,
//!   and, when its sealing keys came on standard input, when standard input closes: then it ends with the
//!   program that started it (decision 10). With `--link` it asks the control plane for its policy and
//!   reports to it, signed with its control key, whose public half the ready line gives (decision 27).
//!   With `--services` it also answers the key set alone on a second listener, for the apps on the
//!   networks it joins (decision 7).
//! - `openapi`: writes the `OpenAPI` file of the gateway's own actions (decision 66).
//!
//! Secrets never stand on the command line: the address of a PostgreSQL store and the file of sealing keys
//! come from the environment or from a file.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use ever_one_app_gateway_core::{Entry, Pin, Profile, Reach, Settings};
use ever_one_app_gateway_server::link::{Link, LinkSettings, LinkTo, REPORT_EVERY};
use ever_one_app_gateway_server::serve::{Apps, Limits, Listen, Serve, Services, system_clock};
use ever_one_app_gateway_server::shell::Shell;
use ever_one_app_gateway_server::store::Store;
use ever_one_app_gateway_server::vault::Vault;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

#[path = "gateway/enrollment.rs"]
mod enrollment;
#[path = "gateway/isolation.rs"]
mod isolation;

/// The `OpenAPI` file of the gateway's own actions, as it goes into the image.
const OPENAPI: &str = include_str!("../../openapi.json");

/// The most bytes of sealing keys read from standard input: thousands of keys, far beyond any rotation.
const KEYS_MOST: usize = 64 * 1024;

#[derive(Debug, Parser)]
#[command(
    name = "ever-app-gateway",
    version,
    about = "The app gateway, server form (spec 088)"
)]
struct Program {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serves one gateway.
    Serve(Box<ServeArgs>),
    /// End every session and reopen first-administrator setup on this server.
    #[cfg(target_os = "linux")]
    Recover(enrollment::Recover),
    /// Verifies an isolated cluster deployment, without a gateway identity, store or keys.
    CheckIsolation(isolation::Check),
    /// Writes the `OpenAPI` file of the gateway's own actions.
    Openapi,
}

#[derive(Debug, clap::Args)]
struct ServeArgs {
    /// The gateway (`gtw_…`).
    #[arg(long, env = "EVER_APP_GATEWAY_ID")]
    gateway: String,
    /// The workspace (`wks_…`).
    #[arg(long, env = "EVER_APP_GATEWAY_WORKSPACE")]
    workspace: String,
    /// The host of the home, such as `apps.example.com`.
    #[arg(long, env = "EVER_APP_GATEWAY_HOME")]
    home: String,
    /// A JSON file `{"key": <public JWK>, "owner": "cp_…"}`: whose first policy document is taken.
    #[arg(long, env = "EVER_APP_GATEWAY_PIN")]
    pin: PathBuf,
    /// The store: `file:<path>` for SQLite, or a `postgres://` address. Read from the environment, so that
    /// a password never stands in the list of processes.
    #[arg(long, env = "EVER_APP_GATEWAY_STORE", hide_env_values = true)]
    store: String,
    /// The schema of a PostgreSQL store.
    #[arg(long, env = "EVER_APP_GATEWAY_SCHEMA", default_value = "app_gateway")]
    schema: String,
    /// The file of sealing keys, or `-` for standard input (the local profile, decision 10).
    #[arg(long, env = "EVER_APP_GATEWAY_KEYS")]
    keys: PathBuf,
    /// The front listener: `port:<address>:<port>`, or `socket:<path>` (Unix).
    #[arg(long, env = "EVER_APP_GATEWAY_FRONT")]
    front: String,
    /// Which ways to an app this gateway has.
    #[arg(long, env = "EVER_APP_GATEWAY_REACH", value_enum)]
    reach: ReachArg,
    /// The host where the apps' ports are (`route: {port}`).
    #[arg(long, env = "EVER_APP_GATEWAY_APP_HOST", default_value = "127.0.0.1")]
    app_host: String,
    /// The edge proxy's inner listener, a local socket (decision 8, Unix): with `--reach node`, every app is
    /// reached there.
    #[arg(long, env = "EVER_APP_GATEWAY_INNER")]
    inner: Option<PathBuf>,
    /// A folder for the daily copies of a file store (decision 19), on a node.
    #[arg(long, env = "EVER_APP_GATEWAY_COPIES")]
    copies: Option<PathBuf>,
    /// The local profile on this port (S2 section 8). Without it: behind `https`.
    #[arg(long, env = "EVER_APP_GATEWAY_LOCAL_PORT")]
    local_port: Option<u16>,
    /// Address ranges of the entry in front, as named at installation (S2 section 2, step 9).
    #[arg(
        long = "entry-range",
        env = "EVER_APP_GATEWAY_ENTRY_RANGES",
        value_delimiter = ','
    )]
    entry_ranges: Vec<String>,
    /// The control plane: `port:<address>:<port>`, or `socket:<path>` (Unix), which the agent of a node
    /// carries on to One. Without it the gateway takes no policy and reports nothing.
    #[arg(long, env = "EVER_APP_GATEWAY_LINK", requires = "link_audience")]
    link: Option<String>,
    /// One's origin as the gateway was installed with it, such as `https://one.example.com`: every signed
    /// request names it (plan section 3, L1).
    #[arg(long, env = "EVER_APP_GATEWAY_LINK_AUDIENCE", requires = "link")]
    link_audience: Option<String>,
    /// The digest of this program's image, which its reports name.
    #[arg(long, env = "EVER_APP_GATEWAY_DIGEST")]
    digest: Option<String>,
    /// The services listener, `<address>:<port>` (decision 7): only the key set
    /// (`/.well-known/ever-apps/jwks.json`), for the apps on the networks the gateway joins. On a
    /// node it listens inside the gateway's container, on no port of the host.
    #[arg(long, env = "EVER_APP_GATEWAY_SERVICES")]
    services: Option<SocketAddr>,
    /// Enable first-claim setup through the authenticated parent process's
    /// inherited pipes. Only available on a private, file-backed node.
    #[arg(long)]
    admin_pipe: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ReachArg {
    /// A plain process or a person's computer: ports.
    Machine,
    /// A node: the edge proxy's inner listener (`--inner`).
    Node,
    /// A cluster: services.
    Cluster,
}

fn main() -> ExitCode {
    let program = Program::parse();
    match program.command {
        #[cfg(target_os = "linux")]
        Command::Recover(command) => command.run(),
        Command::CheckIsolation(check) => check.run(),
        Command::Openapi => {
            let mut out = std::io::stdout().lock();
            if out.write_all(OPENAPI.as_bytes()).is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Command::Serve(args) => {
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .json()
                .init();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                tracing::error!("no runtime");
                return ExitCode::FAILURE;
            };
            let served = runtime.block_on(serve(*args));
            // A read of standard input that waits cannot be stopped; the drain is done, so nothing waits
            // for it.
            runtime.shutdown_background();
            match served {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    tracing::error!(%error, "the gateway ends");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

/// Why the program could not serve.
#[derive(Debug, thiserror::Error)]
enum Failed {
    #[error("{0}")]
    Said(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

async fn serve(args: ServeArgs) -> Result<(), Failed> {
    if args.admin_pipe {
        enrollment::check(&args)?;
    }
    if matches!(args.reach, ReachArg::Cluster)
        && !(args.store.starts_with("postgres://") || args.store.starts_with("postgresql://"))
    {
        return Err(Failed::Said(
            "a cluster gateway requires its PostgreSQL store".into(),
        ));
    }
    let pin = std::fs::read_to_string(&args.pin)?;
    let pin: Pin =
        serde_json::from_str(&pin).map_err(|error| Failed::Said(format!("the pin: {error}")))?;
    let from_input = args.keys.as_os_str() == "-";
    let keys = sealing_keys(&args.keys, from_input).await?;
    let vault = Vault::read(&args.gateway, &keys)
        .map_err(|error| Failed::Said(format!("the sealing keys: {error}")))?;
    drop(keys);
    let store = open_store(&args.store, &args.schema).await?;
    let gateway = args.gateway.clone();
    let services = args.services.map(|address| Services {
        address,
        home: args.home.clone(),
    });
    let settings = Settings {
        gateway: args.gateway,
        workspace: args.workspace,
        pin,
        home: args.home,
        profile: args
            .local_port
            .map_or(Profile::Web, |port| Profile::Local { port }),
        entry: Entry {
            local_socket: args.front.starts_with("socket:"),
            ranges: args.entry_ranges,
        },
        reach: match args.reach {
            ReachArg::Machine => Reach::Machine,
            ReachArg::Node => Reach::Node,
            ReachArg::Cluster => Reach::Cluster,
        },
    };
    let apps = apps(settings.reach, args.app_host, args.inner)?;
    let front = listen(&args.front)?;
    if !args.admin_pipe && store.enrolled().await.map_err(enrollment::failed)? {
        return Err(Failed::Said(
            "this node requires its private setup pipe".into(),
        ));
    }
    let shell = Arc::new(Shell::new(settings.clone(), store.clone(), vault));
    let link = link(&shell, gateway, args.link, args.link_audience, args.digest).await?;
    let admin = if args.admin_pipe {
        let control = link
            .as_ref()
            .ok_or_else(|| Failed::Said("node requires its link".into()))?
            .key()
            .jwk();
        let node = store
            .enroll(&settings, &control)
            .await
            .map_err(enrollment::failed)?;
        shell.enroll(node.clone()).map_err(enrollment::failed)?;
        Some(node)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let _owner = enrollment::listen(&shell, &front, admin.is_some())?;
    let serve = Serve {
        shell,
        limits: Limits::default(),
        clock: system_clock(),
        apps,
        copies: args.copies,
    };
    let running = serve
        .start_serving(front, services)
        .await
        .map_err(|error| Failed::Said(error.to_string()))?;
    ready(&running, link.as_ref())?;
    let stop = CancellationToken::new();
    let linked = link.map(|link| tokio::spawn(link.with_probes(&running).run(stop.clone())));
    watch(admin, from_input).await;
    tracing::info!("draining");
    stop.cancel();
    if let Some(linked) = linked
        && linked.await.is_err()
    {
        tracing::warn!("the link ended badly");
    }
    let drained = running.drain().await;
    tracing::info!(clean = drained.clean, "drained");
    store.close().await;
    Ok(())
}

fn ready(
    running: &ever_one_app_gateway_server::serve::Running,
    link: Option<&Link>,
) -> Result<(), Failed> {
    let front = match &running.front {
        Listen::Port(address) => format!("port:{address}"),
        #[cfg(unix)]
        Listen::Socket(path) => format!("socket:{}", path.display()),
    };
    let mut ready = serde_json::json!({ "ready": true, "front": front });
    if let Some(link) = link {
        ready["control"] = link.key().jwk();
    }
    if let Some(services) = running.services {
        ready["services"] = services.to_string().into();
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "{ready}")?;
    out.flush()?;
    drop(out);
    tracing::info!(%front, "serving");
    Ok(())
}

/// The sealing keys: from standard input up to the first empty line, or from a file.
async fn sealing_keys(path: &Path, from_input: bool) -> Result<zeroize::Zeroizing<String>, Failed> {
    if !from_input {
        return Ok(zeroize::Zeroizing::new(std::fs::read_to_string(path)?));
    }
    // Room for the keys up front: a string that grows would leave copies of them behind.
    let mut keys = zeroize::Zeroizing::new(String::with_capacity(KEYS_MOST));
    let mut input = tokio::io::stdin();
    let mut line = [0_u8; 1];
    // Up to the first empty line, so that standard input stays open and its end can be seen later.
    let mut last = b'\n';
    loop {
        if input.read(&mut line).await? == 0 {
            break;
        }
        let [byte] = line;
        if byte == b'\n' && last == b'\n' && !keys.is_empty() {
            break;
        }
        if keys.len() == KEYS_MOST {
            return Err(Failed::Said(
                "the sealing keys: more than 64 KiB".to_owned(),
            ));
        }
        last = byte;
        keys.push(char::from(byte));
    }
    Ok(keys)
}

/// The store: a file, which only the gateway's user may read (plan section 3, L3), or PostgreSQL.
async fn open_store(store: &str, schema: &str) -> Result<Store, Failed> {
    let store = if let Some(path) = store.strip_prefix("file:") {
        let path = Path::new(path);
        #[cfg(unix)]
        ever_one_app_gateway_server::store::private_file(path)?;
        Store::file(path).await
    } else {
        Store::postgres(store, schema).await
    };
    store.map_err(|error| Failed::Said(format!("the store: {error}")))
}

/// The link to the control plane, when `--link` names it: with the control key, made on the first start.
async fn link(
    shell: &Arc<Shell>,
    gateway: String,
    to: Option<String>,
    audience: Option<String>,
    digest: Option<String>,
) -> Result<Option<Link>, Failed> {
    let (Some(to), Some(audience)) = (to, audience) else {
        return Ok(None);
    };
    let to = LinkTo::read(&to).map_err(|error| Failed::Said(error.to_string()))?;
    let settings = LinkSettings {
        to,
        audience,
        digest,
        report_every: REPORT_EVERY,
    };
    let link = Link::new(Arc::clone(shell), gateway, settings, system_clock()).await;
    let link = link.map_err(|error| Failed::Said(format!("the link: {error}")))?;
    Ok(Some(link))
}

/// Where the apps of ports are: on a node behind the edge's inner listener, else on `--app-host`.
fn apps(reach: Reach, host: String, inner: Option<PathBuf>) -> Result<Apps, Failed> {
    match (reach, inner) {
        #[cfg(unix)]
        (Reach::Node, Some(path)) => Ok(Apps::Inner(path)),
        (Reach::Node, _) => Err(Failed::Said(
            "`--reach node` needs `--inner`, the edge proxy's inner socket (Unix)".to_owned(),
        )),
        (_, Some(_)) => Err(Failed::Said(
            "`--inner` is the way of a node: it needs `--reach node`".to_owned(),
        )),
        (_, None) => Ok(Apps::Host(host)),
    }
}

fn listen(front: &str) -> Result<Listen, Failed> {
    if let Some(address) = front.strip_prefix("port:") {
        let address: SocketAddr = address
            .parse()
            .map_err(|_| Failed::Said(format!("not an address and port: {address}")))?;
        return Ok(Listen::Port(address));
    }
    #[cfg(unix)]
    if let Some(path) = front.strip_prefix("socket:") {
        return Ok(Listen::Socket(PathBuf::from(path)));
    }
    Err(Failed::Said(format!(
        "a front listener is `port:<address>:<port>` or `socket:<path>`, not {front}"
    )))
}

async fn watch(node: Option<ever_one_app_gateway_server::store::Enrollment>, from_input: bool) {
    if let Some(node) = node {
        tokio::select! {
            ()=ended(false)=>{},
            ()=enrollment::run(&node)=>{},
        }
    } else {
        ended(from_input).await;
    }
}

/// Returns when the program has to end: a signal, or the end of standard input when the keys came that way.
async fn ended(watch_input: bool) {
    let input = async {
        if !watch_input {
            return std::future::pending().await;
        }
        let mut input = tokio::io::stdin();
        let mut sink = [0_u8; 256];
        while input.read(&mut sink).await.is_ok_and(|read| read > 0) {}
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = term => {}
        () = input => {}
    }
}
