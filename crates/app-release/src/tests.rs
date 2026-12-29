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
fn retain_the_exact_approved_bytes_for_a_provider() -> Result<()> {
    let source = Source::parse(REPO)?;
    let (key, pem) = ecdsa::generate_p256()?;
    let package = package()?;
    let mut bytes = seal(&package, REPO, "v1.0.0", None, &key)?;
    let release = verify(&source, None, &bytes, &pem)?;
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
