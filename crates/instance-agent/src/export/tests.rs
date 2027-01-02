use std::pin::pin;
use std::sync::atomic::AtomicUsize;
use std::task::{Context, Poll};

use axum::Router;
use axum::body::Bytes as Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{any, get, put};

use super::*;
use crate::launcher::Process;

/// What every presigned URL of these tests carries: it must never show up anywhere.
const SIGNATURE: &str = "X-Amz-Signature=5ecre75ecre75ecre7";

#[derive(Clone, Default)]
struct Store {
    parts: Arc<Mutex<BTreeMap<usize, Vec<u8>>>>,
    object: Arc<Mutex<Vec<u8>>>,
    fail_first: Arc<AtomicUsize>,
    attempts: Arc<AtomicUsize>,
    refuse: Arc<AtomicBool>,
}

async fn put_part(State(s): State<Store>, Path(n): Path<usize>, body: Body) -> StatusCode {
    s.attempts.fetch_add(1, Ordering::SeqCst);
    if s.refuse.load(Ordering::SeqCst) {
        return StatusCode::FORBIDDEN;
    }
    if s.fail_first.load(Ordering::SeqCst) > 0 {
        s.fail_first.fetch_sub(1, Ordering::SeqCst);
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    s.parts.lock().unwrap().insert(n, body.to_vec());
    StatusCode::OK
}

async fn get_object(State(s): State<Store>) -> Vec<u8> {
    s.object.lock().unwrap().clone()
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    base
}

async fn store() -> (Store, String) {
    let s = Store::default();
    let app = Router::new()
        .route("/part/{n}", put(put_part))
        .route("/object", get(get_object))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(s.clone());
    (s, serve(app).await)
}

/// A server that promises `promised` bytes, sends `sent` of them, and then hangs up or (`silent`)
/// says nothing more.
async fn broken_server(promised: usize, sent: Vec<u8>, silent: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/copy?{SIGNATURE}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {promised}\r\n\r\n");
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&sent).await;
            if silent {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            let _ = socket.shutdown().await;
        }
    });
    url
}

fn noise(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).unwrap();
    bytes
}

/// A scratch directory, removed with the test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ia-export-{name}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    /// The names directly below `rel` (empty when it does not exist).
    fn names(&self, rel: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.join(rel))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A workspace whose ciphertext spans two 5 MiB parts.
fn tree(dir: &Dir) -> Vec<Root> {
    tree_of(dir, 6 * 1024 * 1024)
}

fn tree_of(dir: &Dir, incompressible: usize) -> Vec<Root> {
    let ws = dir.join("workspace");
    std::fs::create_dir_all(ws.join("repo/node_modules")).unwrap();
    std::fs::write(ws.join("repo/a.txt"), b"alpha").unwrap();
    std::fs::write(ws.join("repo/node_modules/x.js"), b"excluded").unwrap();
    std::fs::write(ws.join("noise.bin"), noise(incompressible)).unwrap();
    std::fs::create_dir_all(dir.join("memory")).unwrap();
    std::fs::write(dir.join("memory/notes.md"), b"remember").unwrap();
    vec![
        Root::new("workspace", ws),
        Root::new("memory", dir.join("memory")),
    ]
}

fn plan(base: &str, n: usize, part_size: u64) -> ExportUpload {
    ExportUpload {
        urls: (1..=n)
            .map(|i| format!("{base}/part/{i}?{SIGNATURE}"))
            .collect(),
        part_size,
        expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
    }
}

fn args(base: &str, n: usize, recipient: &str) -> ExportWorkspaceArgs {
    ExportWorkspaceArgs {
        export_id: "exp_1".into(),
        upload: plan(base, n, MIN_PART_SIZE),
        recipient: recipient.into(),
    }
}

fn archive(roots: Vec<Root>) -> Archive {
    Archive::with_roots(reqwest::Client::new(), roots)
        .with_retry(Duration::from_millis(10))
        .with_stall(Duration::from_secs(20))
}

fn code<T: std::fmt::Debug>(r: Result<T, CommandError>) -> String {
    r.unwrap_err().code
}

/// Decision 20: the parts are exactly `part_size` but the last, retried on a 5xx, and the
/// joined object verifies with the instance's identity against the answered manifest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_streams_parts_that_verify() {
    let (s, base) = store().await;
    let dir = Dir::new("parts");
    let archive = archive(tree(&dir));
    let pair = wx::generate();
    s.fail_first.store(2, Ordering::SeqCst);
    let done = archive
        .export(&args(&base, 4, &pair.recipient), Some(&pair.recipient))
        .await
        .unwrap();
    assert_eq!(done.parts, 2);
    assert_eq!(
        s.attempts.load(Ordering::SeqCst),
        4,
        "two retries, then two parts"
    );
    let parts = s.parts.lock().unwrap().clone();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[&1].len() as u64, MIN_PART_SIZE, "a full first part");
    let joined: Vec<u8> = parts.values().flatten().copied().collect();
    assert_eq!(joined.len() as u64, done.ciphertext_bytes);
    let claimed: Manifest =
        serde_json::from_value(serde_json::to_value(&done.manifest).unwrap()).unwrap();
    let figures = wx::verify(joined.as_slice(), &pair.identity, &claimed).unwrap();
    assert_eq!(figures.file_count, 3, "node_modules left out");
}

/// The splitter: an output that ends exactly on a part boundary sends no empty part; one byte
/// more is a third, one-byte part.
#[tokio::test]
async fn the_parts_split_exactly() {
    for (len, sizes) in [
        (2048usize, vec![1024usize, 1024]),
        (2049, vec![1024, 1024, 1]),
        (10, vec![10]),
    ] {
        let (s, base) = store().await;
        let data = noise(len);
        let mut source: &[u8] = &data;
        let uploaded = upload(
            &reqwest::Client::new(),
            &mut source,
            &plan(&base, 4, 1024),
            1024,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        let stored = s.parts.lock().unwrap().clone();
        let got: Vec<usize> = stored.values().map(Vec::len).collect();
        assert_eq!(got, sizes);
        assert_eq!(uploaded.parts as usize, sizes.len());
        assert_eq!(uploaded.bytes, len as u64);
        let joined: Vec<u8> = stored.values().flatten().copied().collect();
        assert_eq!(joined, data);
        assert_eq!(uploaded.sha256, hex::encode(Sha256::digest(&data)));
    }
}

/// Counts what is read of an endless supply of bytes.
struct Counted {
    left: usize,
    read: Arc<AtomicUsize>,
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let n = buf.remaining().min(self.left).min(700);
        buf.put_slice(&vec![7u8; n]);
        self.left -= n;
        self.read.fetch_add(n, Ordering::SeqCst);
        Poll::Ready(Ok(()))
    }
}

/// Memory stays bounded: a part is in the store before a byte of the next one is read from the
/// packer, however large the workspace is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_part_is_held_at_a_time() {
    let read = Arc::new(AtomicUsize::new(0));
    let seen: Arc<Mutex<Vec<usize>>> = Arc::default();
    let app = Router::new().route("/part/{n}", {
        let (read, seen) = (read.clone(), seen.clone());
        put(move |_: Body| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            seen.lock().unwrap().push(read.load(Ordering::SeqCst));
            StatusCode::OK
        })
    });
    let base = serve(app).await;
    let source = Counted {
        left: 64 * 1024,
        read: read.clone(),
    };
    let done = upload(
        &reqwest::Client::new(),
        &mut pin!(source),
        &plan(&base, 20, 8 * 1024),
        8 * 1024,
        Duration::from_millis(10),
    )
    .await
    .unwrap();
    assert_eq!(done.parts, 8);
    let parts: Vec<usize> = (1..=8).map(|n| n * 8 * 1024).collect();
    assert_eq!(*seen.lock().unwrap(), parts);
}

/// The refusals before anything is read or sent, and the store's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_export_refuses_what_it_cannot_do() {
    let (s, base) = store().await;
    let dir = Dir::new("refuse");
    let archive = archive(tree(&dir));
    let pair = wx::generate();
    let other = wx::generate();
    let good = args(&base, 4, &pair.recipient);
    assert_eq!(code(archive.export(&good, None).await), "no_recipient");
    assert_eq!(
        code(
            archive
                .export(&args(&base, 4, &other.recipient), Some(&pair.recipient))
                .await
        ),
        "recipient_mismatch"
    );
    let refused = |edit: &dyn Fn(&mut ExportWorkspaceArgs)| {
        let mut a = good.clone();
        edit(&mut a);
        code(Archive::check_export(&a, Some(&pair.recipient)))
    };
    assert_eq!(
        refused(&|a| a.upload.expires_at = OffsetDateTime::now_utc() - time::Duration::minutes(1)),
        "upload_expired"
    );
    for (what, edit) in [
        (
            "parts S3 would refuse",
            &(|a: &mut ExportWorkspaceArgs| a.upload.part_size = MIN_PART_SIZE - 1)
                as &dyn Fn(&mut ExportWorkspaceArgs),
        ),
        ("parts this process could not hold", &|a| {
            a.upload.part_size = MAX_PART_SIZE + 1;
        }),
        ("no part URL", &|a| a.upload.urls.clear()),
        ("more parts than S3 takes", &|a| {
            a.upload.urls = vec![a.upload.urls[0].clone(); MAX_PARTS + 1];
        }),
        ("a URL over plain http", &|a| {
            a.upload.urls[2] = format!("http://store.example.com/p?{SIGNATURE}");
        }),
        ("no URL at all", &|a| {
            a.upload.urls[0] = "/srv/workspace".into();
        }),
        ("an id with a line break", &|a| {
            a.export_id = "exp\n1".into();
        }),
        ("no id", &|a| a.export_id.clear()),
    ] {
        assert_eq!(refused(edit), "bad_args", "{what}");
    }
    assert!(
        Archive::check_export(&good, Some(&pair.recipient)).is_ok(),
        "nothing else is wrong with them"
    );
    assert_eq!(s.attempts.load(Ordering::SeqCst), 0, "nothing sent yet");
    // One URL for a two-part export.
    assert_eq!(
        code(
            archive
                .export(&args(&base, 1, &pair.recipient), Some(&pair.recipient))
                .await
        ),
        "too_large"
    );
    // A refusal is final: one attempt, no retry.
    s.attempts.store(0, Ordering::SeqCst);
    s.refuse.store(true, Ordering::SeqCst);
    assert_eq!(
        code(archive.export(&good, Some(&pair.recipient)).await),
        "upload"
    );
    assert_eq!(s.attempts.load(Ordering::SeqCst), 1);
}

#[test]
fn presigned_urls_go_over_tls_or_stay_on_this_machine() {
    for url in [
        "https://store.example.com/b/k?x=1",
        "http://127.0.0.1:9000/b/k",
        "http://[::1]:9000/b/k",
        "http://localhost:9000/b/k",
    ] {
        assert!(usable_url(url), "{url}");
    }
    for url in [
        "http://store.example.com/b/k",
        "http://192.0.2.4/b/k",
        "http://127.0.0.1.example.com/b/k",
        "http://localhost.example.com/b/k",
        "file:///etc/passwd",
        "ftp://store.example.com/b",
        "store.example.com/b",
        "",
    ] {
        assert!(!usable_url(url), "{url}");
    }
}

/// A packer whose output and report the test writes.
struct FakePacker {
    output: Vec<u8>,
    report: String,
    code: i32,
}

#[async_trait::async_trait]
impl Launcher for FakePacker {
    async fn spawn(&self, _: LaunchSpec) -> anyhow::Result<Process> {
        Ok(Process::ended(&self.output, &self.report, self.code))
    }
}

/// What was uploaded must hash to what the packer says it wrote: a stream cut short or changed on
/// its way fails the command. So does a packer that failed after it wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_that_is_not_the_packers_fails_the_export() {
    let dir = Dir::new("cut");
    let pair = wx::generate();
    let (manifest, sealed) =
        wx::pack(&tree_of(&dir, 400_000), &pair.recipient, Vec::new()).unwrap();
    let report = serde_json::to_string(&Report::Manifest(manifest)).unwrap();
    let failed = serde_json::to_string(&Report::Error(fail("pack", "a file changed"))).unwrap();
    let mut changed = sealed.clone();
    changed[sealed.len() / 2] ^= 1;
    for (output, report, exit, outcome) in [
        (sealed.clone(), &report, 0, None),
        (
            sealed[..sealed.len() / 2].to_vec(),
            &report,
            0,
            Some("pack"),
        ),
        (changed, &report, 0, Some("pack")),
        (sealed.clone(), &failed, 1, Some("pack")),
        (sealed.clone(), &report, 137, Some("pack")),
        (sealed, &"Killed".to_owned(), 137, Some("pack")),
    ] {
        let (_, base) = store().await;
        let archive = archive(Vec::new()).with_worker(Worker::Launched {
            launcher: Arc::new(FakePacker {
                output,
                report: format!("starting\n{report}\n"),
                code: exit,
            }),
            exe: PathBuf::from("ever-instance-agent"),
        });
        let answer = archive
            .export(&args(&base, 4, &pair.recipient), Some(&pair.recipient))
            .await;
        assert_eq!(
            answer.as_ref().err().map(|e| e.code.as_str()),
            outcome,
            "{report} {exit}: {answer:?}"
        );
    }
}

fn fetch_args(id: &str, url: String, manifest: &Manifest, overwrite: bool) -> RestoreWorkspaceArgs {
    RestoreWorkspaceArgs {
        restore_id: id.into(),
        phase: RestorePhase::Fetch,
        url: Some(url),
        manifest: Some(to_wire(manifest.clone())),
        overwrite,
    }
}

/// An export and a fresh machine to restore it on.
struct Restore {
    source: Dir,
    target: Dir,
    instance: wx::KeyPair,
    manifest: Manifest,
    sealed: Vec<u8>,
    archive: Archive,
}

impl Restore {
    fn new() -> Self {
        let source = Dir::new("source");
        let instance = wx::generate();
        let (manifest, sealed) =
            wx::pack(&tree_of(&source, 400_000), &instance.recipient, Vec::new()).unwrap();
        let target = Dir::new("target");
        let archive = archive(vec![
            Root::new("workspace", target.join("workspace")),
            Root::new("memory", target.join("memory")),
        ]);
        Self {
            source,
            target,
            instance,
            manifest,
            sealed,
            archive,
        }
    }

    /// Prepares a key for `id` and answers Ever One's hand-over for it: the same payload,
    /// re-encrypted to the restore key.
    fn hand_over(&self, id: &str) -> Vec<u8> {
        let recipient = self.archive.prepare(id).unwrap().recipient.unwrap();
        let mut copy = Vec::new();
        wx::reencrypt(
            self.sealed.as_slice(),
            &self.instance.identity,
            &recipient,
            &mut copy,
        )
        .unwrap();
        copy
    }

    /// Nothing of the export is on the disk, not even below a staging directory.
    fn nothing_left(&self) {
        assert_eq!(self.target.names(""), Vec::<String>::new());
        assert!(!self.archive.needs_cleaning());
    }
}

/// Decision 16, 42: prepare → a recipient; fetch with that key restores `workspace` (not `memory`,
/// the memory repo's checkout); the key is gone after the fetch; a second fetch is `no_key`; a
/// target holding files needs `overwrite` (the key stays meanwhile) and keeps the old entries; a
/// copy for another key fails `decrypt` and drops the key; a manifest is required.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_prepares_a_key_and_unpacks_the_hand_over() {
    let (s, base) = store().await;
    let r = Restore::new();
    let (archive, target) = (&r.archive, &r.target);
    *s.object.lock().unwrap() = r.hand_over("rst_1");
    assert!(archive.holds_key("rst_1"));
    let object = format!("{base}/object?{SIGNATURE}");
    let mut no_manifest = fetch_args("rst_1", object.clone(), &r.manifest, false);
    no_manifest.manifest = None;
    assert_eq!(code(archive.fetch(&no_manifest).await), "bad_args");
    let plain = fetch_args(
        "rst_1",
        "http://store.example.com/copy".into(),
        &r.manifest,
        false,
    );
    assert_eq!(code(archive.fetch(&plain).await), "bad_args");
    let fetch = fetch_args("rst_1", object.clone(), &r.manifest, false);
    let done = archive.fetch(&fetch).await.unwrap();
    assert_eq!(done.file_count, Some(r.manifest.file_count));
    assert_eq!(
        std::fs::read(target.join("workspace/repo/a.txt")).unwrap(),
        b"alpha"
    );
    assert!(!target.join("workspace/repo/node_modules").exists());
    assert_eq!(
        target.names(""),
        ["workspace"],
        "memory comes from its repo"
    );
    assert!(!archive.holds_key("rst_1"), "the key goes with the fetch");
    assert_eq!(code(archive.fetch(&fetch).await), "no_key");

    *s.object.lock().unwrap() = r.hand_over("rst_2");
    std::fs::write(target.join("workspace/repo/a.txt"), b"changed").unwrap();
    let mut second = fetch_args("rst_2", object.clone(), &r.manifest, false);
    assert_eq!(code(archive.fetch(&second).await), "target_not_empty");
    assert_eq!(
        std::fs::read(target.join("workspace/repo/a.txt")).unwrap(),
        b"changed",
        "never written over"
    );
    assert!(archive.holds_key("rst_2"), "a refused target keeps the key");
    second.overwrite = true;
    archive.fetch(&second).await.unwrap();
    assert_eq!(
        std::fs::read(target.join("workspace/repo/a.txt")).unwrap(),
        b"alpha"
    );
    let names = target.names("workspace");
    let aside = names
        .iter()
        .find(|n| n.starts_with(".before-restore-"))
        .expect("the old entries are kept");
    assert_eq!(
        std::fs::read(target.join(&format!("workspace/{aside}/repo/a.txt"))).unwrap(),
        b"changed"
    );
    assert_eq!(names.len(), 3, "no staging directory stays: {names:?}");

    // A copy that does not decrypt with the key fails `decrypt`, and the key goes.
    let _ = r.hand_over("rst_3");
    s.object.lock().unwrap().clone_from(&r.sealed);
    let wrong = fetch_args("rst_3", object, &r.manifest, true);
    assert_eq!(code(archive.fetch(&wrong).await), "decrypt");
    assert!(!archive.holds_key("rst_3"));
}

/// A download that breaks off or falls silent is `download`: what was unpacked so far is gone, and
/// the key stays, so the same hand-over can be fetched again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_download_leaves_nothing_and_can_be_tried_again() {
    let (s, base) = store().await;
    let mut r = Restore::new();
    let copy = r.hand_over("rst_b");
    let part = copy[..copy.len() - 1000].to_vec();
    let cut = broken_server(copy.len(), part.clone(), false).await;
    let error = r
        .archive
        .fetch(&fetch_args("rst_b", cut, &r.manifest, false))
        .await
        .unwrap_err();
    assert_eq!(error.code, "download", "{error:?}");
    r.nothing_left();
    assert!(r.archive.holds_key("rst_b"));

    r.archive = r.archive.with_stall(Duration::from_millis(300));
    let silent = broken_server(copy.len(), part, true).await;
    let asked = Instant::now();
    let error = r
        .archive
        .fetch(&fetch_args("rst_b", silent, &r.manifest, false))
        .await
        .unwrap_err();
    assert_eq!(error.code, "download", "{error:?}");
    assert!(
        asked.elapsed() < Duration::from_secs(45),
        "given up before the store hung up"
    );
    r.nothing_left();

    r.archive = r.archive.with_stall(Duration::from_secs(20));
    *s.object.lock().unwrap() = copy;
    let again = fetch_args("rst_b", format!("{base}/object"), &r.manifest, false);
    r.archive.fetch(&again).await.unwrap();
    assert_eq!(
        std::fs::read(r.target.join("workspace/noise.bin")).unwrap(),
        std::fs::read(r.source.join("workspace/noise.bin")).unwrap()
    );
}

/// A copy with one changed byte, a copy cut short by the store, and a copy that is not the export
/// the manifest describes: the command fails, nothing of it is left, and the key is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_copy_restores_nothing() {
    let (s, base) = store().await;
    let r = Restore::new();
    let object = format!("{base}/object");
    for (id, check) in [
        ("changed", "decrypt"),
        ("cut", "decrypt"),
        ("another", "sha256_tar"),
    ] {
        let mut copy = r.hand_over(id);
        let mut manifest = r.manifest.clone();
        match id {
            "changed" => {
                let at = copy.len() - 1000;
                copy[at] ^= 1;
            }
            "cut" => copy.truncate(copy.len() - 1000),
            _ => manifest.sha256_tar = "0".repeat(64),
        }
        *s.object.lock().unwrap() = copy;
        let fetch = fetch_args(id, object.clone(), &manifest, false);
        assert_eq!(code(r.archive.fetch(&fetch).await), check, "{id}");
        assert!(!r.archive.holds_key(id), "{id}");
        r.nothing_left();
    }
}

/// An archive store's presigned URLs are good for that store alone: a redirect is not followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_is_not_followed() {
    let asked = Arc::new(AtomicUsize::new(0));
    let other = serve(Router::new().fallback(any({
        let asked = asked.clone();
        move || async move {
            asked.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    })))
    .await;
    let base = serve(Router::new().fallback(any(move || async move {
        let mut headers = HeaderMap::new();
        headers.insert(header::LOCATION, format!("{other}/x").parse().unwrap());
        (StatusCode::TEMPORARY_REDIRECT, headers)
    })))
    .await;
    let dir = Dir::new("redirect");
    let pair = wx::generate();
    let client = crate::app::archive_client(None).unwrap();
    let exporter = Archive::with_roots(client.clone(), tree_of(&dir, 1000))
        .with_retry(Duration::from_millis(1));
    let upload = exporter
        .export(&args(&base, 4, &pair.recipient), Some(&pair.recipient))
        .await;
    assert_eq!(code(upload), "upload");
    let r = Restore::new();
    let fresh = Archive::with_roots(client, vec![Root::new("work", r.target.join("work"))]);
    fresh.prepare("rst_1").unwrap();
    let fetch = fetch_args("rst_1", format!("{base}/copy"), &r.manifest, false);
    assert_eq!(code(fresh.fetch(&fetch).await), "download");
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// Every way a transfer fails: none of the answers holds the URL, its signature or a key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_answer_holds_a_presigned_url_or_a_key() {
    let (s, base) = store().await;
    // A port nobody listens on.
    let closed = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let r = Restore::new();
    let dir = Dir::new("told");
    let exporter = archive(tree(&dir));
    let recipient = r.instance.recipient.clone();
    let mut answers = Vec::new();
    let mut export = async |base: &str, parts: usize| {
        let answer = exporter
            .export(&args(base, parts, &recipient), Some(&recipient))
            .await;
        answers.push(serde_json::to_string(&answer.unwrap_err()).unwrap());
    };
    export(&closed, 4).await;
    export("http://store.example.com", 4).await;
    export(&base, 1).await;
    s.refuse.store(true, Ordering::SeqCst);
    export(&base, 4).await;
    s.refuse.store(false, Ordering::SeqCst);
    s.fail_first.store(100, Ordering::SeqCst);
    export(&base, 4).await;
    let copy = r.hand_over("rst_1");
    let identity = r.archive.key("rst_1").unwrap().identity;
    for url in [
        format!("{closed}/copy?{SIGNATURE}"),
        format!("http://store.example.com/copy?{SIGNATURE}"),
        format!("{base}/missing?{SIGNATURE}"),
        broken_server(copy.len(), copy[..9000].to_vec(), false).await,
        // The store's empty object: the key goes with it.
        format!("{base}/object?{SIGNATURE}"),
        format!("{base}/object?{SIGNATURE}"),
    ] {
        let answer = r
            .archive
            .fetch(&fetch_args("rst_1", url, &r.manifest, false))
            .await;
        answers.push(serde_json::to_string(&answer.unwrap_err()).unwrap());
    }
    assert_eq!(answers.len(), 11);
    for a in &answers {
        for secret in ["X-Amz", "5ecre7", "127.0.0.1", "example.com", "age1"] {
            assert!(!a.contains(secret), "{a}");
        }
        assert!(!a.contains(&identity), "{a}");
    }
    let shown = format!("{:?}", r.archive);
    assert!(!shown.contains(&identity) && !shown.contains("AGE-SECRET"));
}

/// At most eight keys; a key expires on its own; an id is a plain word.
#[tokio::test]
async fn restore_keys_are_capped_and_expire() {
    let short = archive(Vec::new()).with_key_ttl(Duration::from_millis(50));
    let archive = archive(Vec::new());
    for n in 0..9 {
        archive.prepare(&format!("r{n}")).unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(!archive.holds_key("r0"), "the oldest went");
    assert!((1..9).all(|n| archive.holds_key(&format!("r{n}"))));
    short.prepare("r0").unwrap();
    let held = || !short.keys.lock().unwrap().is_empty();
    let asked = Instant::now();
    while held() && asked.elapsed() < Duration::from_secs(30) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!held(), "the timer never dropped it");
    assert!(!short.holds_key("r0"));
    for id in ["", "a b", "a\nb", &"r".repeat(129)] {
        assert_eq!(code(archive.prepare(id)), "bad_args", "{id:?}");
    }
}

/// The staging directories a dead process left are removed; what was moved aside or into place, and
/// the customer's own dot directories, are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleaning_removes_only_staging_directories() {
    let dir = Dir::new("clean");
    for name in [
        ".restore-0123456789abcdef",
        ".before-restore-0123456789abcdef",
        ".restore-me",
        "repo",
    ] {
        std::fs::create_dir_all(dir.join("workspace").join(name)).unwrap();
        std::fs::write(dir.join("workspace").join(name).join("f"), b"x").unwrap();
    }
    let archive = archive(vec![Root::new("workspace", dir.join("workspace"))]);
    assert_eq!(archive.clean().await.unwrap(), 1);
    assert!(!archive.needs_cleaning());
    assert_eq!(
        dir.names("workspace"),
        [".before-restore-0123456789abcdef", ".restore-me", "repo"]
    );
}

/// An error of the workspace's file system is told by its kind: its text may hold a file's name.
#[test]
fn a_pack_error_names_no_file() {
    for kind in [
        io::ErrorKind::Other,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::NotFound,
    ] {
        let source = PackError::Source(io::Error::new(kind, "/srv/workspace/acme/salaries.csv"));
        let e = pack_error(&source);
        assert_eq!(e.code, "pack");
        assert!(!e.detail.contains("salaries"), "{}", e.detail);
    }
    let many = PackError::Source(io::Error::other(wx::Refusal::TooManyEntries(7)));
    assert!(pack_error(&many).detail.contains("more than 7"));
}

/// An answer with very many repositories still fits a frame.
#[test]
fn the_heads_of_an_answer_are_capped() {
    let heads = |n: usize| -> BTreeMap<String, String> {
        (0..n)
            .map(|i| (format!("workspace/repo-{i:05}"), "0".repeat(40)))
            .collect()
    };
    let mut few = heads(100);
    cap_heads(&mut few);
    assert_eq!(few, heads(100));
    let mut many = heads(20_000);
    cap_heads(&mut many);
    assert!(many.len() > 100 && many.contains_key("workspace/repo-00000"));
    assert!(serde_json::to_string(&many).unwrap().len() <= MAX_HEADS_BYTES);
}

#[test]
fn worker_roots_parse() {
    assert_eq!(
        parse_root("workspace=/srv/workspace").unwrap(),
        Root::new("workspace", "/srv/workspace")
    );
    assert!(parse_root("agent=/srv/agent").is_err());
    assert!(parse_root("workspace").is_err());
}
