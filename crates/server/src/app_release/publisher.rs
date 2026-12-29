//! Optional one-command bootstrap. Only an independently supplied fingerprint decides trust.
//! Never prompt in automation, and never fetch a key from an arbitrary location.
use std::io::{IsTerminal as _, Write as _};

use anyhow::{Context as _, Result, ensure};
use sha2::{Digest as _, Sha256};

use super::{Install, Source};

pub(super) fn fingerprint(pem: &str) -> Result<String> {
    let (_, der) = ever_one_crypto::pem_to_der(pem)?;
    Ok(hex::encode(Sha256::digest(der)))
}

fn validate(value: &str) -> Result<String> {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    ensure!(
        hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit()),
        "expected the full 64-digit SHA-256 fingerprint of the publisher's DER public key"
    );
    Ok(hex.to_ascii_lowercase())
}

pub(super) fn requested(args: &Install, source: &Source) -> Result<Option<String>> {
    if let Some(value) = &args.publisher_sha256 {
        return validate(value).map(Some);
    }
    if args.json || args.dry_run || args.release_file.is_some() || !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    write!(
        std::io::stderr(),
        "No publisher approved for {}.\nPaste the publisher's SHA-256 fingerprint from a trusted source, or press Enter to cancel: ",
        source.repository()
    )?;
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if line.trim().is_empty() {
        return Ok(None);
    }
    validate(line.trim()).map(Some)
}

pub(super) fn check(pem: &str, expected: &str) -> Result<()> {
    ensure!(
        fingerprint(pem).ok().as_deref() == Some(expected)
            && ever_one_crypto::ecdsa::kid_of(pem).is_some(),
        "the public key does not match the approved publisher fingerprint"
    );
    Ok(())
}

pub(super) fn ask_to_save() -> bool {
    crate::discovery_cli::confirmed(
        false,
        std::io::stdin().is_terminal(),
        "Verified the release. Remember this publisher for this repository on this computer?",
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
    .unwrap_or(false)
}

pub(super) async fn resolve(source: &Source, tag: Option<&str>, pin: &str) -> Result<String> {
    let pem = source
        .public_key(tag.context("a public release tag is required")?)
        .await?;
    check(&pem, pin)?;
    Ok(pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_independent_fingerprint_can_select_a_public_key() {
        let (_, pem) = ever_one_crypto::ecdsa::generate_p256().unwrap();
        let fingerprint = fingerprint(&pem).unwrap();
        check(&pem, &validate(&fingerprint.to_ascii_uppercase()).unwrap()).unwrap();
        assert!(check(&pem, &"0".repeat(64)).is_err());
        assert!(validate(&fingerprint[..16]).is_err());
        assert!(validate(&"g".repeat(64)).is_err());
        assert!(validate("").is_err());
    }
}
