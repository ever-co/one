//! Exercise the real administrator socket and executable with a controlling
//! terminal inside an isolated user namespace. No host-root access required.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in an isolated test"
)]

#[path = "access/enrolled.rs"]
mod enrolled;
mod running;

use ever_one_app_gateway_core::{
    Answered, Decision, Event, Head, Part, Peer, Reach, Reply, Settings, StoreOp,
};
use ever_one_app_gateway_server::{
    serve::system_clock,
    shell::{Nothing, Outside, Shell, recovery},
    store::{Admission, Enrollment, Store},
    vault::Vault,
};
use ever_one_crypto::es256::Es256Signer;
use ring::digest::{self, SHA256};
use running::{ControlPlane, HOME};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead as _, BufReader},
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};
use zeroize::Zeroizing;

const CLAIM: &str = "/.ever/claim";
const HISTORY: &str = "/.ever/admin/v1/recovery";
const ID: &str = "gtw_1";
const WORKSPACE: &str = "wks_1";

struct Form(Vec<u8>);
impl Outside for Form {
    fn body(&mut self, limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready((self.0.len() <= limit).then(|| std::mem::take(&mut self.0)))
    }
    fn parts(&mut self, _: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        std::future::ready(Vec::new())
    }
}

fn now() -> i64 {
    i64::try_from(system_clock()() / 1000).unwrap()
}

async fn ask(shell: &Shell, path: &str, payload: Option<String>, cookie: Option<&str>) -> Reply {
    let mut fields = vec![
        ("origin".into(), format!("https://{HOME}").into()),
        (
            "content-type".into(),
            "application/x-www-form-urlencoded".into(),
        ),
    ];
    if let Some(value) = cookie {
        fields.push(("cookie".into(), value.into()));
    }
    let head = Head {
        method: if payload.is_some() { "POST" } else { "GET" }.into(),
        host: HOME.into(),
        path: path.into(),
        query: None,
        fields,
        peer: Peer::LocalSocket,
    };
    let mut data = Form(payload.unwrap_or_default().into_bytes());
    let decision = shell
        .event(Event::Request(head), system_clock()(), &mut data)
        .await
        .unwrap();
    let Decision::Answer(reply) = decision else {
        panic!("expected a gateway answer")
    };
    reply
}
fn cookie(reply: &Reply) -> String {
    let (_, field) = reply
        .fields
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .unwrap();
    field.text().unwrap().split(';').next().unwrap().to_owned()
}

fn key() -> Value {
    let (_, signer) = Es256Signer::generate().unwrap();
    signer.public().jwk(&signer.public().thumbprint())
}

struct Fixture {
    state: PathBuf,
    settings: Settings,
    control: Value,
    line: Zeroizing<String>,
}
impl Fixture {
    fn new() -> (Self, ControlPlane) {
        let signed = ControlPlane::new();
        let state = std::env::temp_dir().join(format!("owner-{}", ulid::Ulid::new()));
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let mut settings = running::settings(&signed);
        settings.reach = Reach::Node;
        settings.entry.local_socket = true;
        let public = ever_one_crypto::es256::Es256PublicKey::from_jwk(&Value::Object(
            settings.pin.key.clone(),
        ))
        .unwrap();
        settings
            .pin
            .key
            .clone_from(public.jwk(&public.thumbprint()).as_object().unwrap());
        (
            Self {
                state,
                settings,
                control: key(),
                line: Vault::new_line("one").unwrap(),
            },
            signed,
        )
    }
    async fn open(&self) -> (Store, Enrollment, Arc<Shell>) {
        let file = self.state.join("store.db");
        let store = Store::file(&file).await.unwrap();
        let enrollment = store.enroll(&self.settings, &self.control).await.unwrap();
        let shell = Arc::new(Shell::new(
            self.settings.clone(),
            store.clone(),
            Vault::read(ID, &self.line).unwrap(),
        ));
        shell.enroll(enrollment.clone()).unwrap();
        shell
            .event(Event::Timer, system_clock()(), &mut Nothing)
            .await
            .unwrap();
        (store, enrollment, shell)
    }
}

fn recover_cli(socket: &Path, workspace: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ever-app-gateway"));
    cmd.env_clear()
        .args(["recover", "--socket"])
        .arg(socket)
        .args([
            "--confirm-gateway",
            ID,
            "--workspace",
            workspace,
            "--home",
            HOME,
        ]);
    cmd
}

fn private_terminal(path: &Path) -> Zeroizing<String> {
    // Only the child has the slave end. Never inherit a real terminal and
    // never print the captured line, even on a failed assertion.
    let pty = nix::pty::openpty(None, None).unwrap();
    let mut cmd = recover_cli(path, WORKSPACE);
    let status = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::from(pty.slave))
        .status()
        .unwrap();
    assert!(status.success());
    drop(cmd);
    let mut lines = BufReader::new(File::from(pty.master));
    let mut first = String::new();
    lines.read_line(&mut first).unwrap();
    let mut answer = Zeroizing::new(String::new());
    lines.read_line(&mut answer).unwrap();
    assert!(
        answer
            .trim()
            .starts_with(&format!("https://{HOME}{CLAIM}#"))
    );
    answer
}

async fn first_setup(shell: &Shell, node: &Enrollment, signed: &ControlPlane) -> Reply {
    let (offer, mut parts) = signed.offer(&running::document(1, 8080, "active"));
    let taken = shell
        .event(Event::Policy(offer), system_clock()(), &mut parts)
        .await
        .unwrap();
    assert!(matches!(taken, Decision::PolicyTaken { .. }));
    let fake = "z".repeat(118);
    let hash = digest::digest(&SHA256, fake.as_bytes())
        .as_ref()
        .try_into()
        .unwrap();
    node.arm(hash, now() + 3600, now()).await.unwrap();
    let reply = ask(shell, CLAIM, Some(format!("invite={fake}")), None).await;
    assert_eq!(reply.status, 200);
    reply
}

/// Run the ignored test binary through unshare --user --map-root-user.
#[tokio::test]
#[ignore = "run only inside an isolated Linux user namespace"]
async fn owner_socket_reopens_claim_once_and_ends_all_sessions_across_restart() {
    assert!(nix::unistd::geteuid().is_root());
    let (fixture, signed) = Fixture::new();
    let (store, node, shell) = fixture.open().await;
    let path = fixture.state.join(recovery::NAME);
    let listener = recovery::Listener::bind(shell.clone(), &path).unwrap();
    assert!(recovery::recover(&path, ID, WORKSPACE, HOME).await.is_err());
    let reply = first_setup(&shell, &node, &signed).await;
    let previous = cookie(&reply);
    let data: Value = serde_json::from_str(&reply.body).unwrap();
    let old = data["recovery"][0].as_str().unwrap();
    let app = running::signed_in_at(&store, "ses_secondary", system_clock()()).await;
    let read = StoreOp::SessionGet {
        hash: running::session_hash(&app),
    };
    assert!(matches!(
        store.step(&read, &[]).await,
        Answered::Session(Some(_))
    ));
    assert_eq!(
        ask(&shell, HISTORY, None, Some(&previous)).await.status,
        200
    );
    assert!(
        recovery::recover(&path, ID, "wks_foreign", HOME)
            .await
            .is_err()
    );
    let output = recover_cli(&path, WORKSPACE).output().unwrap();
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(matches!(
        node.observe(now()).await.unwrap(),
        Admission::Claimed
    ));
    let endpoint = path.clone();
    let link = tokio::task::spawn_blocking(move || private_terminal(&endpoint))
        .await
        .unwrap();
    assert!(recovery::recover(&path, ID, WORKSPACE, HOME).await.is_err());
    assert!(matches!(
        store.step(&read, &[]).await,
        Answered::Session(None)
    ));
    assert_eq!(
        ask(&shell, HISTORY, None, Some(&previous)).await.status,
        503
    );
    assert!(matches!(
        node.observe(now()).await.unwrap(),
        Admission::Offered { .. }
    ));
    // Even after the owner's link expires the original pipe can never
    // arm setup again. The owner can retry only on the private socket.
    assert!(node.arm([7; 32], now() + 7200, now() + 3601).await.is_err());
    drop(listener);
    drop(shell);
    drop(node);
    store.close().await;

    let (store, node, shell) = fixture.open().await;
    let fragment = link.trim().split_once('#').unwrap().1;
    let form = || Some(format!("invite={fragment}"));
    let replacement = ask(&shell, CLAIM, form(), None).await;
    assert_eq!(replacement.status, 200);
    assert!(matches!(
        node.observe(now()).await.unwrap(),
        Admission::Claimed
    ));
    assert_ne!(ask(&shell, CLAIM, form(), None).await.status, 200);
    assert_eq!(
        ask(&shell, HISTORY, None, Some(&previous)).await.status,
        401
    );
    assert_eq!(
        ask(&shell, "/.ever/recover", Some(format!("code={old}")), None)
            .await
            .status,
        400
    );
    let shown = ask(&shell, HISTORY, None, Some(&cookie(&replacement))).await;
    assert_eq!(shown.status, 200);
    assert_eq!(shown.body.matches("admin.recover.host").count(), 1);
    assert!(!shown.body.contains(fragment) && !shown.body.contains(old));
    store.close().await;
}
