//! The node's app gateway on the sandbox's Caddy (spec 088): the real program in its container
//! beside Caddy, with its front socket and Caddy's inner listener in the edge's group's folders
//! (A-H67-2, node), two switches under load that lose no request (A-H67-11, restart), and its
//! internal networks with an environment's app. Runs when
//! `test.sh` was started with `EDGE_SANDBOX_GATEWAY=1`, which builds the program and its seeding
//! helper (`ever-one-app-gateway-server`'s example `node-seed`).
//!
//! One sandbox run to an engine: the gateway's re-join removes every internal network of an app
//! gateway's that no route needs, another run's too. CI gives each run an engine of its own.

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_edge_api::{Auth, EdgeProvider as _, EdgeState, HttpRoute, Tls, Upstream};
use ever_one_edge_caddy::{CaddyEdge, UnixAdmin};
use ever_one_node_proto::runtime::{Limits, Restart, RuntimeSpec};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{Sandbox, echo, sandbox, var};
use crate::edge::Start as _;
use crate::edge::app_gateway::{
    AppGateway, Config, EDGE_GROUP, GATEWAY_USER, Gated, Identity, SERVICES_ALIAS, SERVICES_PORT,
    Sockets, internal_network,
};
use crate::edge::container::CaddyStart;
use crate::engine::{ContainerSpec, Engine as _, Mount, NO_NETWORK};

/// The gateway's user and the edge's group in this test.
const UID: u32 = 4242;
const GID: u32 = 4243;
const NOTES: &str = "notes.example.com";

/// What `test.sh` built for this test.
struct Built {
    program: String,
    seed: String,
    target_volume: String,
    image: String,
    state_volume: String,
}

fn built() -> Option<Built> {
    let program = std::env::var("EDGE_SANDBOX_GATEWAY_PROGRAM")
        .ok()
        .filter(|p| !p.is_empty())?;
    Some(Built {
        program,
        seed: var("EDGE_SANDBOX_GATEWAY_SEED"),
        target_volume: var("EDGE_SANDBOX_TARGET_VOLUME"),
        image: var("EDGE_SANDBOX_GATEWAY_IMAGE"),
        state_volume: var("EDGE_SANDBOX_GATEWAY_STATE_VOLUME"),
    })
}

/// A host's accounts with the edge's group as the install leaves it.
fn etc() -> PathBuf {
    let etc = std::env::temp_dir().join(format!("gateway-etc-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&etc).unwrap();
    std::fs::write(
        etc.join("group"),
        format!("root:x:0:\n{EDGE_GROUP}:x:{GID}:\n"),
    )
    .unwrap();
    std::fs::write(
        etc.join("passwd"),
        format!(
            "root:x:0:0::/root:/bin/sh\n{GATEWAY_USER}:x:{UID}:{GID}::/nonexistent:/usr/sbin/nologin\n"
        ),
    )
    .unwrap();
    etc
}

fn chown_all(path: &Path, uid: u32, gid: u32) {
    std::os::unix::fs::chown(path, Some(uid), Some(gid)).unwrap();
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            chown_all(&entry.unwrap().path(), uid, gid);
        }
    }
}

fn empty(folder: &Path) {
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
        }
    }
}

/// The run's numbers, in its output for the lane's notes.
#[allow(
    clippy::print_stderr,
    reason = "the run's numbers, for the lane's notes"
)]
fn say(served: u64, lost: usize) {
    eprintln!("app gateway switches: {served} requests served, {lost} lost");
}

/// `(uid, gid, mode)` of `path`.
fn owner(path: &Path) -> (u32, u32, u32) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    (meta.uid(), meta.gid(), meta.mode() & 0o7777)
}

/// One request to the notes through the edge's public listener. A body goes as a browser sends a
/// form of the app's own page: a `POST` with the app's origin (the gateway refuses a change from
/// any other page, T46).
async fn ask(
    client: &reqwest::Client,
    url: &str,
    session: Option<&str>,
    body: Option<Vec<u8>>,
) -> Result<(u16, String), String> {
    let mut request = match body {
        Some(body) => client
            .post(url)
            .header("Origin", format!("https://{NOTES}"))
            .body(body),
        None => client.get(url),
    };
    if let Some(value) = session {
        request = request.header("Cookie", format!("__Host-ever_app={value}"));
    }
    let request = request
        .header("X-Ever-Route", "app_wiki")
        .header("X-Ever-Identity", "forged")
        .header("X-Forwarded-For", "203.0.113.9");
    let answer = request.send().await.map_err(|e| chain(&e))?;
    let status = answer.status().as_u16();
    Ok((status, answer.text().await.map_err(|e| chain(&e))?))
}

/// An error with each of its causes.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text = format!("{text}: {next}");
        cause = next.source();
    }
    text
}

/// A plain request on the inner listener's socket, as the gateway sends one.
async fn inner(socket: &Path, route: Option<&str>) -> String {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let route = route.map_or(String::new(), |r| format!("X-Ever-Route: {r}\r\n"));
    let head = format!("GET /inside HTTP/1.1\r\nHost: {NOTES}\r\n{route}Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

/// Whether a process of `user` (`uid:gid`) opens the inner listener's socket: `curl` in a container
/// with the run directory, on no network.
async fn reaches_inner(sandbox: &Sandbox, image: &str, user: &str) -> bool {
    let engine = Sandbox::engine();
    let name = format!(
        "{}-reach-{}",
        sandbox.name,
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let spec = ContainerSpec {
        name: name.clone(),
        image: image.into(),
        entrypoint: vec!["curl".into()],
        args: vec![
            "-s".into(),
            "-o".into(),
            "/dev/null".into(),
            "--unix-socket".into(),
            "/run/ever-edge/inner/inner.sock".into(),
            format!("http://{NOTES}/"),
        ],
        env: BTreeMap::new(),
        labels: BTreeMap::from([("ever.sandbox".into(), sandbox.name.clone())]),
        network: NO_NETWORK.into(),
        alias: String::new(),
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: Some(user.into()),
        limits: Limits::default(),
        restart: Restart::Never,
        runtime: RuntimeSpec::default(),
        throttles: Vec::new(),
        mounts: vec![Mount {
            source: sandbox.run_volume.clone(),
            target: "/run/ever-edge".into(),
            read_only: false,
        }],
    };
    let id = engine.create(&spec).await.unwrap();
    engine.start(&id).await.unwrap();
    let mut code = None;
    for _ in 0..300 {
        let ended = engine
            .containers()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.id == id)
            .filter(|c| c.state == "exited");
        if let Some(c) = ended {
            code = c.exit_code;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    engine.remove(&id).await.unwrap();
    code.unwrap_or_else(|| panic!("{name} did not end")) == 0
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one story on a real edge: Caddy with the group, the gateway, the inner listener, two switches, the copy"
)]
async fn edge_app_gateway_serves_through_the_inner_listener_and_switches_without_loss() {
    let (Some(sandbox), Some(built)) = (sandbox(), built()) else {
        return;
    };
    // Caddy with the edge's group, made again with it.
    sandbox.remove_caddy().await;
    let edge = sandbox.config().with_edge_group(Some(GID));
    let admin = Arc::new(UnixAdmin::new(edge.layout().admin_socket()));
    CaddyStart::new(Sandbox::engine(), admin.clone(), edge.clone())
        .start()
        .await
        .unwrap();
    let caddy = Arc::new(CaddyEdge::new(admin, edge.layout()));

    let app = echo("notes").await;
    let mut config = Config::on_node(
        &edge,
        None,
        built.image.clone(),
        Identity {
            gateway: "gtw_1".into(),
            workspace: "wks_1".into(),
            home: "apps.example.com".into(),
        },
    );
    config.program = built.program.clone();
    config.sockets = Sockets::RunVolume(sandbox.run_volume.clone());
    config.state_dir = PathBuf::from("/sandbox/gateway");
    config.state_source = built.state_volume.clone();
    config.etc = etc();
    config.name = format!("{}-app-gateway", sandbox.name);
    config.extra = vec![Mount {
        source: built.target_volume.clone(),
        target: "/target".into(),
        read_only: true,
    }];
    let gateway = AppGateway::new(Sandbox::engine(), caddy.clone(), config.clone()).timing(
        Duration::from_secs(30),
        Duration::from_secs(2),
        Duration::from_secs(20),
    );
    // What an earlier run left.
    gateway.end().await.unwrap();
    gateway.settled().await;
    for folder in ["store", "copies", "config"] {
        empty(&config.state_dir.join(folder));
    }

    gateway.ready_to_serve().await.unwrap();
    let layout = &config.layout;
    assert_eq!(owner(&layout.gateway_folder()), (UID, GID, 0o750));
    assert_eq!(owner(&layout.inner_folder()), (0, GID, 0o2750));
    let seeded = tokio::process::Command::new(&built.seed)
        .arg(&config.state_dir)
        .arg(app.port().to_string())
        .output()
        .await
        .unwrap();
    assert!(
        seeded.status.success(),
        "{}",
        String::from_utf8_lossy(&seeded.stderr)
    );
    let session = String::from_utf8(seeded.stdout).unwrap().trim().to_owned();
    // As the install leaves them: the store the gateway's, the keys its alone, the pin readable.
    chown_all(&config.state_dir.join("store"), UID, GID);
    let keys = config.state_dir.join("config/keys");
    std::os::unix::fs::chown(&keys, Some(UID), Some(GID)).unwrap();
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o400)).unwrap();
    let pin = config.state_dir.join("config/pin.json");
    std::fs::set_permissions(&pin, std::fs::Permissions::from_mode(0o444)).unwrap();

    let mut route = HttpRoute::new(
        "notes/web",
        &[NOTES],
        vec![Upstream {
            process: "res_notes/web".into(),
            port: app.port(),
            address: Some(app.to_string()),
        }],
    );
    route.auth = Auth::App {
        app: "app_notes".into(),
    };
    route.tls = Tls::None;
    caddy
        .apply(&EdgeState {
            generation: 1,
            http_routes: vec![route],
            settings: sandbox.settings(),
            ..EdgeState::default()
        })
        .await
        .unwrap();
    let client = sandbox.client(NOTES).await;
    let url = format!("http://{NOTES}:{}/", sandbox.http_port);
    // No gateway yet: the route answers for itself and reaches nothing.
    let (status, body) = ask(&client, &url, Some(session.as_str()), None)
        .await
        .unwrap();
    assert_eq!(status, 503, "{body}");
    assert!(!body.contains("upstream=notes"), "{body}");

    // A-H67-2 on a node.
    assert_eq!(gateway.switch().await.unwrap(), 1);
    assert_eq!(
        owner(&layout.gateway_folder().join("apps-1.sock")),
        (UID, GID, 0o660)
    );
    let inner_socket = layout.inner_folder().join("inner.sock");
    assert_eq!(owner(&inner_socket), (0, GID, 0o660));
    let (status, body) = ask(&client, &url, Some(session.as_str()), None)
        .await
        .unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("upstream=notes"), "{body}");
    assert!(body.contains("header:x-ever-identity="), "{body}");
    assert!(!body.contains("forged"), "the caller's own is gone: {body}");
    assert!(
        !body.contains("x-ever-route"),
        "the inner listener took it off: {body}"
    );
    assert!(
        body.contains("header:x-forwarded-for=127.0.0.1\n"),
        "{body}"
    );
    assert!(body.contains("header:x-forwarded-proto=https\n"), "{body}");
    assert!(
        body.contains(&format!("header:x-forwarded-host={NOTES}\n")),
        "{body}"
    );
    let (status, body) = ask(&client, &url, None, None).await.unwrap();
    assert_ne!(status, 200, "{body}");
    assert!(!body.contains("upstream=notes"), "nobody signed in: {body}");
    // The inner listener serves a route by its app's id only; the socket's group decides who
    // may send it one.
    let without = inner(&inner_socket, None).await;
    assert!(without.starts_with("HTTP/1.1 404"), "{without}");
    let with = inner(&inner_socket, Some("app_notes")).await;
    assert!(
        with.contains("upstream=notes") && with.contains("path=/inside"),
        "{with}"
    );
    assert!(!with.contains("x-ever-route"), "{with}");
    assert!(reaches_inner(&sandbox, &built.image, &format!("5000:{GID}")).await);
    assert!(!reaches_inner(&sandbox, &built.image, "5000:5000").await);

    // A-H67-11 (restart): two switches while 8 clients send without a pause.
    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(AtomicU64::new(0));
    let lost = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut load = Vec::new();
    for n in 0..8_u8 {
        let (stop, served, lost) = (stop.clone(), served.clone(), lost.clone());
        let (client, url, session) = (client.clone(), url.clone(), session.clone());
        load.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let body = (n % 2 == 1).then(|| vec![n; 64 * 1024]);
                match ask(&client, &url, Some(session.as_str()), body).await {
                    Ok((200, text)) if text.contains("upstream=notes") => {
                        served.fetch_add(1, Ordering::Relaxed);
                    }
                    other => lost
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(format!("{other:?}")),
                }
            }
        }));
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(gateway.switch().await.unwrap(), 2);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(gateway.switch().await.unwrap(), 3);
    tokio::time::sleep(Duration::from_secs(2)).await;
    stop.store(true, Ordering::Relaxed);
    for task in load {
        task.await.unwrap();
    }
    let lost = std::mem::take(&mut *lost.lock().unwrap_or_else(PoisonError::into_inner));
    let served = served.load(Ordering::Relaxed);
    say(served, lost.len());
    assert!(
        lost.is_empty(),
        "{} lost: {:?}",
        lost.len(),
        &lost[..lost.len().min(5)]
    );
    assert!(served > 100, "{served}");
    gateway.settled().await;
    let engine = Sandbox::engine();
    let mut running: Vec<String> = engine
        .containers()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.name.starts_with(&config.name) && c.state == "running")
        .map(|c| c.name)
        .collect();
    running.sort();
    assert_eq!(running, vec![format!("{}-3", config.name)]);
    for gone in [1, 2] {
        let socket = layout.gateway_folder().join(format!("apps-{gone}.sock"));
        assert!(!socket.exists(), "{}", socket.display());
    }

    // Decision 19: the store's copy, at the program's first minute.
    let folder = config.state_dir.join("copies");
    let mut copied = false;
    for _ in 0..90 {
        copied = std::fs::read_dir(&folder)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".db"));
        if copied {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(copied, "no copy in {}", folder.display());

    internal_networks(
        &sandbox,
        &built.image,
        &gateway,
        &format!("{}-3", config.name),
    )
    .await;

    gateway.end().await.unwrap();
    gateway.settled().await;
    // Its own network, empty now.
    let engine = Sandbox::engine();
    if let Some(own) = engine
        .networks()
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.name == config.name)
    {
        engine.remove_network(&own.id).await.unwrap();
    }
    sandbox.remove_caddy().await;
    let _ = std::fs::remove_dir_all(&config.etc);
}

/// Runs `argv` in the container `name` until it ends: its exit code and what it printed.
async fn run_in(name: &str, argv: &[&str]) -> (Option<i64>, String) {
    let engine = Sandbox::engine();
    let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    let exec = engine
        .exec_start(name, &argv, &BTreeMap::new())
        .await
        .unwrap();
    for _ in 0..300 {
        let state = engine.exec_state(&exec).await.unwrap();
        if !state.running {
            return (state.exit_code, state.output);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{argv:?} did not end in {name}");
}

/// The container `name` of `image` running `argv` on `network`, labelled for the sandbox; one an
/// earlier run left goes first.
async fn start_on(sandbox: &Sandbox, image: &str, name: &str, network: &str, argv: &[&str]) {
    let engine = Sandbox::engine();
    gone(name).await;
    let spec = ContainerSpec {
        name: name.into(),
        image: image.into(),
        entrypoint: vec![argv[0].into()],
        args: argv[1..].iter().map(|a| (*a).to_owned()).collect(),
        env: BTreeMap::new(),
        labels: BTreeMap::from([("ever.sandbox".into(), sandbox.name.clone())]),
        network: network.into(),
        alias: String::new(),
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: None,
        limits: Limits::default(),
        restart: Restart::Never,
        runtime: RuntimeSpec::default(),
        throttles: Vec::new(),
        mounts: Vec::new(),
    };
    let id = engine.create(&spec).await.unwrap();
    engine.start(&id).await.unwrap();
}

/// The container `name` stopped and removed, when there is one.
async fn gone(name: &str) {
    let engine = Sandbox::engine();
    let containers = engine.containers().await.unwrap();
    if let Some(c) = containers.iter().find(|c| c.name == name) {
        let _ = engine.stop(&c.id, 0).await;
        engine.remove(&c.id).await.unwrap();
    }
}

/// The network `name` removed with its members off it first, when there is one.
async fn network_gone(name: &str) {
    let engine = Sandbox::engine();
    let networks = engine.networks().await.unwrap();
    if let Some(n) = networks.iter().find(|n| n.name == name) {
        for member in engine.members(&n.id).await.unwrap() {
            engine.disconnect(&n.id, &member.name).await.unwrap();
        }
        engine.remove_network(&n.id).await.unwrap();
    }
}

/// Whether the network `network` has the container `name`.
async fn has(network: &str, name: &str) -> bool {
    let members = Sandbox::engine().members(network).await.unwrap();
    members.iter().any(|m| m.name == name)
}

/// The default route of the container `name` (its interface and gateway), from `/proc/net/route`;
/// none when it has none.
async fn default_route(name: &str) -> Option<(String, std::net::Ipv4Addr)> {
    let (code, table) = run_in(name, &["cat", "/proc/net/route"]).await;
    assert_eq!(code, Some(0), "{table}");
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.get(1) != Some(&"00000000") {
            return None;
        }
        let gateway = u32::from_str_radix(fields.get(2)?, 16).ok()?;
        Some((
            fields[0].to_owned(),
            std::net::Ipv4Addr::from(gateway.to_le_bytes()),
        ))
    })
}

/// A listener of this test on the host's network, outside every container network: it answers
/// `outside` to each request. Says its port.
async fn outside() -> u16 {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut seen, mut buffer) = (Vec::new(), [0_u8; 1024]);
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buffer[..n]),
                    }
                }
                let _ = stream.write_all(b"outside\n").await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// A stand-in database: it answers `db` on port 5432 once it read a request's head.
const DATABASE: &str = "my $s = IO::Socket::INET->new(LocalPort => 5432, Listen => 5, ReuseAddr => 1) \
    or die $!; while (my $c = $s->accept) { while (defined(my $l = <$c>)) { last if $l =~ /^\r?$/ } \
    print $c \"db\\n\"; close $c }";

/// On a real engine: the gateway that serves (`serving`, on its own internal network) and an
/// environment's gated app on the environment's internal network, with a database in the
/// environment that is not gated.
#[allow(
    clippy::too_many_lines,
    reason = "one story on a real engine: the networks before, joined, and after the route goes"
)]
async fn internal_networks(sandbox: &Sandbox, image: &str, gateway: &AppGateway, serving: &str) {
    let engine = Sandbox::engine();
    let environment = format!("{}-env", sandbox.name);
    let internal = internal_network(&environment);
    let (app, database) = (format!("{environment}-app"), format!("{environment}-db"));
    for name in [&app, &database] {
        gone(name).await;
    }
    network_gone(&internal).await;
    network_gone(&environment).await;
    // An environment's network as the workloads make it (a bridge with a way out), the sandbox's.
    let labels = BTreeMap::from([("ever.sandbox".to_owned(), sandbox.name.clone())]);
    engine
        .create_network(&environment, &labels, false)
        .await
        .unwrap();
    start_on(sandbox, image, &app, &environment, &["sleep", "600"]).await;
    start_on(
        sandbox,
        image,
        &database,
        &environment,
        &["perl", "-MIO::Socket::INET", "-e", DATABASE],
    )
    .await;
    let route = default_route(&app).await.expect("the app's default route");
    let port = outside().await;
    let outside = format!("http://{}:{port}/", route.1);
    let found = engine.containers().await.unwrap();
    let database_id = &found.iter().find(|c| c.name == database).unwrap().id;
    let at = engine.inspect(database_id, &environment).await.unwrap().ip;
    let at = format!("http://{}:5432/", at.expect("the database's address"));
    let fetch = |url: &str| {
        let url = url.to_owned();
        ["curl", "-s", "--http0.9", "-m", "5"]
            .into_iter()
            .map(str::to_owned)
            .chain([url])
            .collect::<Vec<String>>()
    };
    let run = |name: &str, argv: Vec<String>| {
        let name = name.to_owned();
        async move {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            run_in(&name, &argv).await
        }
    };
    // The app's way out and its environment's database, before the gateway comes.
    assert_eq!(
        run(&app, fetch(&outside)).await,
        (Some(0), "outside\n".into())
    );
    assert_eq!(run(&app, fetch(&at)).await, (Some(0), "db\n".into()));

    gateway
        .rejoin(&Gated::from([(
            environment.clone(),
            std::collections::BTreeSet::from([app.clone()]),
        )]))
        .await
        .unwrap();
    let made = engine.networks().await.unwrap();
    let made = made.iter().find(|n| n.name == internal).unwrap();
    assert!(made.internal, "{made:?}");
    let mut members: Vec<String> = engine
        .members(&internal)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.name)
        .collect();
    members.sort();
    let mut wanted = vec![app.clone(), serving.to_owned()];
    wanted.sort();
    assert_eq!(members, wanted, "the gateway and the gated app alone");
    assert!(
        !has(&environment, serving).await,
        "never on the environment's own"
    );
    // (b) The app keeps its default route through its environment, and its way out.
    assert_eq!(default_route(&app).await, Some(route.clone()));
    assert_eq!(
        run(&app, fetch(&outside)).await,
        (Some(0), "outside\n".into())
    );
    // (c) It gets the key set from the gateway, and nothing else.
    let key_set =
        format!("http://{SERVICES_ALIAS}:{SERVICES_PORT}/.well-known/ever-apps/jwks.json");
    let (code, body) = run_in(&app, &["curl", "-sf", "-m", "10", &key_set]).await;
    assert_eq!(code, Some(0), "{body}");
    assert!(body.contains("\"keys\""), "{body}");
    let other = format!("http://{SERVICES_ALIAS}:{SERVICES_PORT}/");
    let (_, status) = run_in(
        &app,
        &[
            "curl",
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            &other,
        ],
    )
    .await;
    assert_eq!(status, "404");
    // (a) From inside the gateway: no default route, and nothing outside answers.
    assert_eq!(default_route(serving).await, None);
    // Nor does it route between the environments' networks.
    let (code, forward) = run_in(serving, &["cat", "/proc/sys/net/ipv4/ip_forward"]).await;
    assert_eq!((code, forward.trim()), (Some(0), "0"), "{forward}");
    let (code, body) = run(serving, fetch(&outside)).await;
    assert_ne!(code, Some(0), "{body}");
    // (d) Nor does the environment's database, which is not gated.
    let (code, body) = run(serving, fetch(&at)).await;
    assert_ne!(code, Some(0), "{body}");

    // (e) The route goes: its internal network goes, with no container left on it.
    gateway.rejoin(&Gated::new()).await.unwrap();
    let left = engine.networks().await.unwrap();
    assert!(!left.iter().any(|n| n.name == internal), "{left:?}");
    assert!(has(&environment, &app).await, "the app stays on its own");
    assert_eq!(default_route(&app).await, Some(route));

    for name in [&app, &database] {
        gone(name).await;
    }
    network_gone(&environment).await;
}
