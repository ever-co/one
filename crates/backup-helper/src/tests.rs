use std::io::{Cursor, Write as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ever_one_provisioner_mocks::s3::{S3Config, S3Mock};
use ever_one_s3::{Client, Endpoint, StaticSecrets};

use crate::dump::{Source, argv, pack};
use crate::pgpass::PassFile;
use crate::plan::{DumpPlan, PartUrl, parse};
use crate::upload::{HttpSink, PartSink, PartWriter};

const PASSWORD: &str = "Abcdefghij0123456789Abcdefghij0123456789";
const MIB: usize = 1024 * 1024;

fn plan_json(recipient: &str, parts: &[(u32, String)]) -> String {
    serde_json::json!({
        "engine": "postgres", "host": "db-app", "port": 5432, "user": "ever_backup",
        "databases": ["app"], "globals": true, "recipients": [recipient],
        "chunk": MIB, "part_size": 5 * MIB,
        "parts": parts.iter().map(|(n, u)| serde_json::json!({"number": n, "url": u})).collect::<Vec<_>>(),
        "meta": {"engine": "postgres", "method": "pg_dump"}
    })
    .to_string()
}

fn plan(recipient: &str, parts: &[(u32, String)]) -> DumpPlan {
    serde_json::from_str(&plan_json(recipient, parts)).unwrap()
}

/// The password comes on its own line in a password's shape, or `-`; nothing else passes, and no
/// error repeats it. The plan's names cannot be options, and its part URLs are numbered.
#[test]
fn the_input_is_a_shaped_password_line_and_a_checked_plan() {
    let r = ever_one_workspace_export::generate().recipient;
    let parts = [(1, "https://store.example/p1".to_owned())];
    let good = format!("password {PASSWORD}\n{}", plan_json(&r, &parts));
    let input = parse(&good).unwrap();
    assert_eq!(input.password.as_deref(), Some(PASSWORD));
    assert!(!format!("{input:?}").contains(PASSWORD), "Debug redacts it");
    assert!(
        parse(&format!("password -\n{}", plan_json(&r, &parts)))
            .unwrap()
            .password
            .is_none()
    );
    for bad in [
        "password short",
        "password",
        "PGPASSWORD=x",
        "password Abc'",
    ] {
        let e = parse(&format!("{bad}\n{}", plan_json(&r, &parts))).unwrap_err();
        assert!(!e.contains("short") && !e.contains("Abc'"), "{e}");
    }
    let mut hostile: serde_json::Value = serde_json::from_str(&plan_json(&r, &parts)).unwrap();
    hostile["databases"] = serde_json::json!(["--file=/etc/passwd"]);
    assert!(parse(&format!("password -\n{hostile}")).is_err());
    let mut gap: serde_json::Value = serde_json::from_str(&plan_json(&r, &parts)).unwrap();
    gap["parts"] = serde_json::json!([{"number": 2, "url": "https://store.example/p2"}]);
    assert!(parse(&format!("password -\n{gap}")).is_err());
    let mut extra: serde_json::Value = serde_json::from_str(&plan_json(&r, &parts)).unwrap();
    extra["password"] = serde_json::json!(PASSWORD);
    assert!(
        parse(&format!("password -\n{extra}")).is_err(),
        "no password in the plan"
    );
}

/// The helper dumps Postgres only; its fake dump also reads the fake engine's plans, so an e2e
/// of a `fake` database runs its backup end to end (spec 036 / H15).
#[test]
fn only_the_fake_dump_reads_a_fake_engines_plan() {
    let r = ever_one_workspace_export::generate().recipient;
    let parts = [(1, "https://store.example/p1".to_owned())];
    let mut fake: serde_json::Value = serde_json::from_str(&plan_json(&r, &parts)).unwrap();
    fake["engine"] = serde_json::json!("fake");
    let input = format!("password -\n{fake}");
    assert_eq!(parse(&input).unwrap_err(), "no dump for engine `fake` here");
    let read = crate::plan::parse_for(&input, crate::fake::ENGINES).unwrap();
    assert_eq!(read.plan.engine, "fake");
    let mut other: serde_json::Value = serde_json::from_str(&plan_json(&r, &parts)).unwrap();
    other["engine"] = serde_json::json!("mysql");
    let other = format!("password -\n{other}");
    assert!(crate::plan::parse_for(&other, crate::fake::ENGINES).is_err());
}

/// The dump clients' argv holds host, port, user and database, never a password.
#[test]
fn a_clients_argv_holds_no_password() {
    let p = plan(&ever_one_workspace_export::generate().recipient, &[]);
    let globals = argv(&p, "globals.sql");
    assert_eq!(
        &globals[..3],
        ["pg_dumpall", "--globals-only", "--no-role-passwords"]
    );
    let app = argv(&p, "app");
    assert_eq!(app[0], "pg_dump");
    assert!(app.contains(&"--dbname=app".to_owned()) && app.contains(&"-w".to_owned()));
    assert!(!app.iter().chain(&globals).any(|a| a.contains(PASSWORD)));
}

/// A sink that keeps the parts in memory.
type Parts = Arc<Mutex<Vec<(u32, Vec<u8>)>>>;

#[derive(Clone, Default)]
struct Memory(Parts);

impl PartSink for Memory {
    fn put(&mut self, number: u32, _url: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.0.lock().unwrap().push((number, bytes));
        Ok(())
    }
}

/// Full parts go out as they fill, the tail at the end; an upload past its URLs fails by name.
#[test]
fn parts_go_out_as_they_fill_and_never_past_their_urls() {
    let urls: Vec<PartUrl> = (1..=3)
        .map(|n| PartUrl {
            number: n,
            url: format!("https://store.example/{n}"),
        })
        .collect();
    let sink = Memory::default();
    let mut w = PartWriter::new(sink.clone(), urls.clone(), 10);
    w.write_all(&[7_u8; 25]).unwrap();
    assert_eq!(
        sink.0.lock().unwrap().len(),
        2,
        "two full parts out before the end"
    );
    let up = w.finish().unwrap();
    let parts = sink.0.lock().unwrap().clone();
    assert_eq!(
        parts.iter().map(|(n, b)| (*n, b.len())).collect::<Vec<_>>(),
        [(1, 10), (2, 10), (3, 5)]
    );
    assert_eq!((up.parts, up.bytes), (3, 25));
    let mut over = PartWriter::new(Memory::default(), urls[..1].to_vec(), 10);
    let e = over.write_all(&[1_u8; 25]).unwrap_err();
    assert!(e.to_string().contains("outgrew its 1 part URLs"), "{e}");
}

/// The password file is mode 0600 in its own directory and is gone after `forget`, and when its
/// guard drops on any other path.
#[test]
fn the_password_file_is_private_and_goes() {
    let dir = std::env::temp_dir().join(format!("ever-helper-{}", std::process::id()));
    let mut file = PassFile::create(&dir, "db-app", 5432, "ever_backup", PASSWORD).unwrap();
    let path = file.path().unwrap().to_owned();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("db-app:5432:*:ever_backup:{PASSWORD}\n")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    file.forget();
    assert!(!path.exists());
    let dropped = PassFile::create(&dir, "db-app", 5432, "ever_backup", PASSWORD).unwrap();
    let path = dropped.path().unwrap().to_owned();
    drop(dropped);
    assert!(!path.exists(), "the guard removes it");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Decisions 11-12, against the S3 double: two dumps stream through the helper into presigned
/// parts; One completes the upload; the object verifies as a backup archive with the helper's
/// figures, and the bucket holds no plaintext SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dump_reaches_the_bucket_only_as_ciphertext() {
    let s3 = S3Mock::spawn(S3Config::default()).await.unwrap();
    let (ak, sk, region) = s3.credentials();
    let client = Client::new(
        reqwest::Client::new(),
        Endpoint {
            name: "double".into(),
            endpoint: s3.base_url.clone(),
            region,
            bucket: "ever-one-archive-test".into(),
            path_style: true,
        },
        Arc::new(StaticSecrets::new(ak, sk)),
    )
    .unwrap();
    let key = "ever-backups/ws/res/2026/12/bk_1.tar.zst.age";
    let upload = client.create_multipart(key).await.unwrap();
    let parts: Vec<(u32, String)> = (1..=4)
        .map(|n| {
            (
                n,
                client
                    .presign_part(key, &upload, n, Duration::from_secs(600))
                    .unwrap(),
            )
        })
        .collect();
    let identity = ever_one_workspace_export::generate();
    let p = plan(&identity.recipient, &parts);
    let marker = "CREATE TABLE plaintext_marker_table";
    // 24 MiB of SQL (it compresses to about 30 %): more than one 5 MiB part of ciphertext.
    let mut sql = format!("{marker} (id int);\n").into_bytes();
    let mut seed = 7_u64;
    while sql.len() < 24 * MIB {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        sql.extend_from_slice(format!("INSERT INTO t VALUES ('{seed:016x}');\n").as_bytes());
    }
    let entries = u32::try_from(sql.len().div_ceil(MIB)).unwrap();
    let globals = b"CREATE ROLE app_reader;\n".to_vec();
    let outcome = tokio::task::spawn_blocking(move || {
        pack(
            &p,
            HttpSink::new(Duration::from_secs(60)).unwrap(),
            |name, _last| {
                let bytes = if name == "globals.sql" {
                    globals.clone()
                } else {
                    sql.clone()
                };
                Ok(Source {
                    reader: Box::new(Cursor::new(bytes)),
                    done: Box::new(|| Ok(())),
                })
            },
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert!(outcome.parts >= 2, "{outcome:?}");
    let listed = client.list_parts(key, &upload).await.unwrap();
    assert_eq!(listed.len(), outcome.parts as usize);
    client
        .complete_multipart(key, &upload, &listed)
        .await
        .unwrap();
    let object = s3.object("ever-one-archive-test", key).unwrap();
    assert_eq!(object.len() as u64, outcome.bytes_cipher);
    let haystack = String::from_utf8_lossy(&object);
    assert!(
        !haystack.contains(marker) && !haystack.contains("INSERT INTO"),
        "the bucket holds no plaintext SQL"
    );
    let manifest = ever_one_workspace_export::Manifest {
        file_count: outcome.file_count,
        bytes: outcome.bytes_plain,
        sha256_tar: outcome.sha256_tar.clone(),
        sha256_ciphertext: outcome.sha256_cipher.clone(),
        git_heads: std::collections::BTreeMap::new(),
        skipped: 0,
        format: outcome.format.clone(),
    };
    ever_one_workspace_export::verify_in(
        &object[..],
        &identity.identity,
        &manifest,
        &["meta", "dump", "volume"],
    )
    .unwrap();
    assert_eq!(
        outcome.streams,
        [("globals.sql".to_owned(), 1), ("app".to_owned(), entries)]
    );
}
