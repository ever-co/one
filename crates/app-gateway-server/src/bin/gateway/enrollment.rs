//! The private node parent owns both ends of this command channel. One
//! bounded line per command, no filesystem listener and no reset operation.
use super::{Failed, ServeArgs, system_clock};
#[cfg(target_os = "linux")]
use ever_one_app_gateway_server::shell::recovery;
use ever_one_app_gateway_server::store::{Enrollment, StoreError};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

#[cfg(target_os = "linux")]
pub(super) fn listen(
    shell: &std::sync::Arc<super::Shell>,
    front: &super::Listen,
    enabled: bool,
) -> Result<Option<recovery::Listener>, Failed> {
    if !enabled {
        return Ok(None);
    }
    let super::Listen::Socket(front) = front else {
        return Err(Failed::Said("private socket required".into()));
    };
    Ok(Some(recovery::Listener::bind(
        shell.clone(),
        &front.with_file_name(recovery::NAME),
    )?))
}

#[cfg(target_os = "linux")]
#[derive(Debug, clap::Args)]
pub(super) struct Recover {
    /// Path to admin.sock in the current private gateway generation.
    #[arg(long)]
    socket: std::path::PathBuf,
    /// Confirm the exact gateway whose sessions and recovery codes will end.
    #[arg(long)]
    confirm_gateway: String,
    /// The gateway's workspace, including its wks_ prefix.
    #[arg(long)]
    workspace: String,
    /// The gateway's exact home hostname.
    #[arg(long)]
    home: String,
}

#[cfg(target_os = "linux")]
impl Recover {
    pub(super) fn run(self) -> std::process::ExitCode {
        use std::{
            io::{self, IsTerminal as _, Write as _},
            process::ExitCode,
        };
        let show = || -> io::Result<()> {
            if !io::stdout().is_terminal() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let link = runtime.block_on(recovery::recover(
                &self.socket,
                &self.confirm_gateway,
                &self.workspace,
                &self.home,
            ))?;
            writeln!(
                io::stdout().lock(),
                "All sessions ended. Open this one-time link privately within one hour.\n{}",
                link.as_str()
            )
        };
        if show().is_err() {
            let _ = writeln!(
                io::stderr().lock(),
                "Recovery was not confirmed. Use a private terminal as root and check the current socket and gateway identity."
            );
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }
}

pub(super) fn check(args: &ServeArgs) -> Result<(), Failed> {
    #[cfg(target_os = "linux")]
    if !nix::unistd::geteuid().is_root()
        && matches!(args.reach, super::ReachArg::Node)
        && args.keys.as_os_str() == "-"
        && args.store.starts_with("file:")
        && args.front.starts_with("socket:")
        && args
            .link
            .as_deref()
            .is_some_and(|s| s.starts_with("socket:"))
        && args.digest.is_some()
        && args.services.is_none()
        && args.local_port.is_none()
        && args.entry_ranges.is_empty()
        && !std::io::IsTerminal::is_terminal(&std::io::stdin())
        && !std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = args;
    Err(Failed::Said("private enrollment requires an unprivileged Linux node, file store, pipes and Unix sockets".into()))
}

pub(super) fn failed(_: StoreError) -> Failed {
    Failed::Said("private node setup refused".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    id: String,
    command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Observe,
    Arm { hash: [u8; 32], expires_at: i64 },
}

pub(super) async fn run(node: &Enrollment) {
    let now = system_clock();
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    loop {
        let mut line = Vec::new();
        if (&mut input)
            .take(1025)
            .read_until(b'\n', &mut line)
            .await
            .is_err()
            || line.len() > 1024
            || line.last() != Some(&b'\n')
        {
            return;
        }
        let Ok(Request { id, command }) = serde_json::from_slice::<Request>(&line) else {
            return;
        };
        let Ok(at) = i64::try_from(now() / 1000) else {
            return;
        };
        if at == 0 || id.len() != 26 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return;
        }
        let accepted = match command {
            Command::Observe => true,
            Command::Arm { hash, expires_at } => node.arm(hash, expires_at, at).await.is_ok(),
        };
        let Ok(status) = node.observe(at).await else {
            return;
        };
        let reply = json!({"id":id,"ok":accepted,"binding":node.binding(),"claim":status});
        if output
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .is_err()
            || output.flush().await.is_err()
        {
            return;
        }
    }
}
