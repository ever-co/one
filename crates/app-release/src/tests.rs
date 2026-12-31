use super::*;
use ever_app_package::{PackageBuild, PackageFile, PackageInput, write_package};

const REPO: &str = "https://github.com/acme/notes";
const DOCUMENT: &[u8] = b"kind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: static\n    static:\n      dir: public\n";

fn package() -> Result<WrittenPackage> {
    write_package(PackageInput {
        name: "notes",
        version: "1.0.0",
        form: PackageForm::Static,
        commit: Some("0123456789abcdef0123456789abcdef01234567"),
        build: PackageBuild {
            strategy: "app".into(),
            adapter: None,
            repeatable: true,
            cleared: None,
        },
        marks: vec![],
        spec: DOCUMENT,
        worker: vec![],
        assets: vec![PackageFile::new("index.html", b"Notes")],
        migrations: vec![],
        tools: None,
        image: None,
    })
    .map_err(|_| anyhow::anyhow!("fixture"))
}

#[test]
fn detached_registry_signature_only_reassembles_the_original_release() -> Result<()> {
    use detached::{Signature, split};
    let (key, pem) = ecdsa::generate_p256()?;
    let source = Source::parse(REPO)?;
    let other = Source::parse("https://github.com/acme/other")?;
    let wrong = Source::parse(&format!("{REPO}/releases/tag/v2.0.0"))?;
    let package = package()?;
    let digest = &package.head.digest;
    let mut bytes = seal(&package, REPO, "v1.0.0", None, &key)?;
    let parts = split(&source, &bytes, &pem)?;
    assert_eq!(parts.manifest, package.manifest);
    assert_eq!(parts.blobs, package.blobs);
    let select = || Signature::check(&source, digest, &parts.statement, &pem);
    assert!(Signature::check(&other, digest, &parts.statement, &pem).is_err());
    assert!(Signature::check(&wrong, digest, &parts.statement, &pem).is_err());
    assert!(Signature::check(&source, &hash(b"other"), &parts.statement, &pem).is_err());
    assert!(
        Signature::check(
            &source,
            digest,
            &parts.statement,
            &ecdsa::generate_p256()?.1
        )
        .is_err()
    );
    assert!(Signature::check(&source, digest, &bytes, &pem).is_err());
    assert!(select()?.required(b"bad manifest").is_err());
    assert_eq!(
        select()?.required(&parts.manifest)?.len(),
        parts.blobs.len()
    );
    assert_eq!(select()?.attach(&parts.manifest, &parts.blobs)?, bytes);
    let mut bad = parts.blobs;
    let first = bad.values_mut().next().context("missing layer")?;
    first[0] ^= 1;
    assert!(select()?.attach(&parts.manifest, &bad).is_err());
    bad.pop_first();
    assert!(select()?.attach(&parts.manifest, &bad).is_err());
    bytes.push(b'\n');
    assert!(split(&source, &bytes, &pem).is_err());
    Ok(())
}

#[test]
fn signed_records_follow_the_exact_attachment() -> Result<()> {
    let source = Source::parse(REPO)?;
    let (key, pem) = ecdsa::generate_p256()?;
    let package = package()?;
    let mut bytes = seal(&package, REPO, "v1.0.0", None, &key)?;
    let report = records::sign(&source, &bytes, &key, 123, 456)?;
    let checked = records::check(&source, &bytes, &pem, &report)?;
    assert_eq!(checked["provenance"]["package"], package.head.digest);
    assert_eq!(
        checked["provenance"]["commit"],
        package.head.config.commit.as_deref().context("commit")?
    );
    assert_eq!(checked["provenance"]["attachment"], hash(&bytes));
    assert_eq!(
        checked["parts"].as_array().map(Vec::len),
        Some(package.blobs.len())
    );
    assert_eq!(checked["noticeCoverage"], "none");
    assert!(records::sign(&source, &bytes, &key, 456, 123).is_err());
    let (other, public) = ecdsa::generate_p256()?;
    assert!(records::sign(&source, &bytes, &other, 1, 1).is_err());
    assert!(records::check(&source, &bytes, &public, &report).is_err());
    let encoded = std::str::from_utf8(&report)?;
    for (field, replacement) in [
        (r#""finishedAt":456"#, r#""finishedAt":556"#),
        (r#""commit":"0123"#, r#""commit":"9123"#),
    ] {
        let changed = encoded.replacen(field, replacement, 1);
        assert_ne!(changed, encoded);
        assert!(records::check(&source, &bytes, &pem, changed.as_bytes()).is_err());
    }
    bytes.push(b'\n');
    assert!(inspect(&source, None, &bytes, &pem).is_ok());
    assert!(records::check(&source, &bytes, &pem, &report).is_err());
    Ok(())
}

#[test]
fn retain_the_exact_approved_bytes_for_a_provider() -> Result<()> {
    let source = Source::parse(REPO)?;
    let (key, pem) = ecdsa::generate_p256()?;
    let package = package()?;
    let mut bytes = seal(&package, REPO, "v1.0.0", None, &key)?;
    let release = verify(&source, None, &bytes, &pem)?;
    let plan = review_local(&source, None, &bytes, &pem, Some(release.details()))?;
    assert_eq!(plan.report["previousRightsHash"], plan.report["rightsHash"]);
    assert_eq!(plan.report["expandedRights"], false);
    assert_eq!(plan.report["previous"]["package"], release.details().digest);
    assert_eq!(plan.release?.envelope_digest(), release.envelope_digest());
    assert!(review_local(&source, Some("v9.9.9"), &bytes, &pem, None).is_err());
    let wrong_key = ecdsa::generate_p256()?.1;
    assert!(review_local(&source, None, &bytes, &wrong_key, None).is_err());
    assert_eq!(release.repository(), REPO);
    assert_eq!(
        release.publisher_digest(),
        hash(&ever_one_crypto::pem_to_der(&pem)?.1)
    );
    assert_eq!(release.envelope_digest(), hash(&bytes));
    assert_eq!(release.document_digest(), package.head.config.spec);
    assert_eq!(release.details().digest, package.head.digest);
    assert_eq!(release.manifest(), package.manifest);
    assert_eq!(release.blobs(), &package.blobs);
    // Reformatting leaves the signature valid but invalidates an attachment approval.
    bytes.push(b'\n');
    let different = verify(&source, None, &bytes, &pem)?;
    assert_ne!(different.envelope_digest(), release.envelope_digest());
    assert_eq!(different.details().digest, release.details().digest);
    Ok(())
}

#[test]
fn signed_database_metadata_is_inspectable_but_cannot_be_deployed() -> Result<()> {
    use ever_app_package::MigrationFile;
    let (key, pem) = ecdsa::generate_p256()?;
    let source = Source::parse(REPO)?;
    let document=b"version: 2\nkind: app\nname: notes\nspec:\n  appSpecVersion: 2\n  runtime:\n    form: worker\n    worker:\n      entry: dist/index.js\n      compatibilityDate: '2026-01-01'\n      nodeCompatibility: false\n  needs:\n    - { name: db, type: sql, engines: [sqlite], migrations: { dir: migrations } }\n";
    let make = |path: Option<&str>, sql: &[u8]| {
        let steps = path.map(|p| MigrationFile {
            file: PackageFile::new(p, sql),
            phase: None,
        });
        write_package(PackageInput {
            name: "notes",
            version: "1.0.0",
            form: PackageForm::Worker,
            commit: Some("0123456789abcdef0123456789abcdef01234567"),
            build: PackageBuild {
                strategy: "prebuilt".into(),
                ..PackageBuild::default()
            },
            marks: vec![],
            spec: document,
            worker: vec![PackageFile::new("index.js", b"export default {};")],
            assets: vec![],
            migrations: steps.into_iter().collect(),
            tools: None,
            image: None,
        })
        .map_err(|_| anyhow::anyhow!("migration fixture"))
    };
    let schema = b"CREATE TABLE notes(id INTEGER PRIMARY KEY);";
    let package = make(Some("db/0001.sql"), schema)?;
    let bytes = seal(&package, REPO, "v1.0.0", None, &key)?;
    let inspected = inspect(&source, None, &bytes, &pem)?;
    let local = review_local(&source, None, &bytes, &pem, None)?;
    assert!(local.release.is_err());
    assert_eq!(local.report["needs"][0]["type"], "sql");
    assert_eq!(local.report["migrations"][0]["digest"], hash(schema));
    assert!(!local.report.to_string().contains("CREATE TABLE"));
    let steps = inspected.config.migrations.context("signed steps")?;
    assert_eq!(steps.files.len(), 1);
    assert_eq!(steps.files[0].digest, hash(schema));
    assert!(verify(&source, None, &bytes, &pem).is_err());
    let (_, other) = ecdsa::generate_p256()?;
    assert!(inspect(&source, None, &bytes, &other).is_err());
    for bad in [
        make(None, schema)?,
        make(Some("other/0001.sql"), schema)?,
        make(Some("db/0001.sql"), b"-- ever: contract\nDROP TABLE notes;")?,
    ] {
        assert!(seal(&bad, REPO, "v1.0.0", None, &key).is_err());
    }
    Ok(())
}

#[test]
fn independent_decisions_must_agree() -> Result<()> {
    let (key, pem) = ecdsa::generate_p256()?;
    let (_, other) = ecdsa::generate_p256()?;
    let bytes = seal(&package()?, REPO, "v1.0.0", None, &key)?;
    let source = Source::parse(&format!("{REPO}/releases/tag/v1.0.0"))?;
    let wrong = Source::parse(&format!("{REPO}/releases/tag/v2.0.0"))?;
    assert!(verify(&source, None, &bytes, &other).is_err());
    assert!(verify(&wrong, Some("v1.0.0"), &bytes, &pem).is_err());
    assert!(verify(&source, Some("v2.0.0"), &bytes, &pem).is_err());
    assert!(
        verify(
            &Source::parse("https://github.com/other/notes")?,
            None,
            &bytes,
            &pem
        )
        .is_err()
    );
    Ok(())
}
