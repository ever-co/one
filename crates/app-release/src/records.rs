//! Signed packing records for OCI distribution. These describe what the
//! packer actually saw. A prebuilt package has no evidence about the
//! upstream compilation, dependency resolution or source checkout.
use super::{
    Authenticated, Deserialize, Result, STANDARD, Serialize, Source, Value, authenticate, ecdsa,
    ensure, hash, read_manifest,
};
use anyhow::Context as _;
use base64::Engine as _;
use serde_json::json;

/// One optional layer next to the release statement on the same OCI subject.
pub const MEDIA_TYPE: &str = "application/vnd.ever.app.records.v1+json";
/// Maximum encoded size, including supplied licence text.
pub const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Records {
    provenance: Provenance,
    parts: Vec<Part>,
    notices: Vec<Notice>,
    signature: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Provenance {
    schema: u8,
    repository: String,
    commit: String,
    tag: String,
    package: String,
    attachment: String,
    publisher: String,
    image: Option<String>,
    strategy: String,
    packer: String,
    version: String,
    started_at: u64,
    finished_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Part {
    name: String,
    media_type: String,
    digest: String,
    size: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Notice {
    part: String,
    path: String,
    digest: String,
    text: String,
}

fn is_notice(path: &str) -> bool {
    let name = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = name
        .strip_suffix(".txt")
        .or_else(|| name.strip_suffix(".md"))
        .unwrap_or(&name);
    [
        "license", "licenses", "licence", "licences", "notice", "notices", "copying",
    ]
    .iter()
    .any(|token| {
        stem == *token
            || stem
                .strip_suffix(token)
                .is_some_and(|s| s.ends_with(['-', '_', '.']))
    })
}

impl Records {
    fn from_release(
        release: &Authenticated,
        started_at: u64,
        finished_at: u64,
        version: &str,
    ) -> Result<Self> {
        ensure!(
            started_at > 0 && finished_at >= started_at,
            "invalid packing interval"
        );
        ensure!(
            !version.is_empty()
                && version.len() <= 64
                && version
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c)),
            "invalid packer version"
        );
        let d = release.details();
        let provenance = Provenance {
            schema: 1,
            repository: release.repository().into(),
            commit: d.config.commit.clone().context("missing commit")?,
            tag: d.tag.clone(),
            package: d.digest.clone(),
            attachment: release.envelope_digest().into(),
            publisher: release.publisher_digest().into(),
            image: d.image.clone(),
            strategy: d.config.build.strategy.clone(),
            packer: "ever-one".into(),
            version: version.into(),
            started_at,
            finished_at,
        };
        let parts = read_manifest(&d.digest, release.manifest())
            .map_err(|_| anyhow::anyhow!("invalid S6 manifest"))?
            .into_iter()
            .map(|p| Part {
                name: p.part.name().into(),
                media_type: p.part.media_type().into(),
                digest: p.digest,
                size: p.size,
            })
            .collect();
        let mut notices = Vec::new();
        let mut remaining = LIMIT;
        for (part, files) in [("assets", &d.assets), ("worker", &d.worker)] {
            for (path, bytes) in files.iter().filter(|(p, _)| is_notice(p)) {
                remaining = remaining
                    .checked_sub(bytes.len())
                    .context("oversized notices")?;
                ensure!(notices.len() < 256, "too many notice files");
                let text = std::str::from_utf8(bytes).context("notices must be UTF-8")?;
                notices.push(Notice {
                    part: part.into(),
                    path: path.clone(),
                    digest: hash(bytes),
                    text: text.into(),
                });
            }
        }
        Ok(Self {
            provenance,
            parts,
            notices,
            signature: String::new(),
        })
    }

    fn message(&self) -> Result<Vec<u8>> {
        let body = serde_json::to_vec(&(
            "ever-one-app-records-v1",
            &self.provenance,
            &self.parts,
            &self.notices,
        ))?;
        ensure!(body.len() <= LIMIT, "oversized App records");
        Ok(body)
    }

    fn report(&self, bytes: &[u8]) -> Value {
        json!({"digest":hash(bytes),"provenance":self.provenance,"parts":self.parts,
            "noticeCount":self.notices.len(),"noticeDigests":self.notices.iter().map(|n|&n.digest).collect::<Vec<_>>(),
            "noticeCoverage":if self.notices.is_empty(){"none"}else{"bundled-files-only"},
            "warning":"Prebuilt output. Upstream build and dependency licence coverage have not been independently verified."})
    }
}

/// Record the author CLI's packing step. Both times are Unix seconds.
/// Use an independent record so repeated builds keep the same S6 digest.
///
/// # Errors
/// A different signer or source, unsupported metadata or excessive records.
pub fn sign(
    source: &Source,
    attachment: &[u8],
    key: &[u8],
    started: u64,
    finished: u64,
) -> Result<Vec<u8>> {
    let pem = ecdsa::public_pem_of(key)?;
    let (release, _) = authenticate(source, source.tag(), attachment, &pem)?;
    let mut records =
        Records::from_release(&release, started, finished, env!("CARGO_PKG_VERSION"))?;
    records.signature = STANDARD.encode(ecdsa::sign_p256(key, &records.message()?)?);
    let bytes = serde_json::to_vec(&records)?;
    ensure!(bytes.len() <= LIMIT, "oversized App records");
    Ok(bytes)
}

/// Verify the records against this exact signed attachment, rebuilding
/// every part and notice independently. Never return raw notice text to
/// a terminal. This review confers no installation rights.
///
/// # Errors
/// Noncanonical records, wrong signer, changed package, notice or origin.
pub fn check(source: &Source, attachment: &[u8], pem: &str, bytes: &[u8]) -> Result<Value> {
    ensure!(bytes.len() <= LIMIT, "oversized App records");
    let records: Records =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid App records"))?;
    let signature = STANDARD
        .decode(&records.signature)
        .context("bad records signature")?;
    let body = records.message()?;
    ensure!(
        serde_json::to_vec(&records)? == bytes && ecdsa::verify_p256(pem, &body, &signature),
        "unverified App records"
    );
    let (release, _) = authenticate(source, source.tag(), attachment, pem)?;
    let p = &records.provenance;
    let expected = Records::from_release(&release, p.started_at, p.finished_at, &p.version)?;
    ensure!(
        expected.message()? == body,
        "records do not describe this signed release"
    );
    Ok(expected.report(bytes))
}
