//! The one document a machine is given (provisioning spec §5.1): `enroll.toml` with a single-use,
//! 15-minute enrollment token, delivered as cloud-init user-data (Hetzner), through the guest agent
//! (Proxmox, PS §5.3) or a short-lived Secret (Kubernetes). It carries no other secret and nothing
//! that names a client or a tenant (PS §5.2).

use crate::{ProvisionError, SecretString, UserData};

/// Where the machine reads it (IA §2.3). The directory the enrollment file lives in: `0700
/// root:root`, made by the image, so a file a writer leaves readable (the Proxmox guest agent's
/// `file-write`) is still unreadable to every other user (spec 016 decision 5, closing spec 015
/// §2.10 #12).
pub const ENROLL_DIR: &str = "/etc/ever-instance-agent/enroll";

/// The enrollment file (IA §2.3, PS §5.1), inside [`ENROLL_DIR`].
pub const ENROLL_TOML_PATH: &str = "/etc/ever-instance-agent/enroll/enroll.toml";

/// The PS §5.1 bound on user-data.
pub const USER_DATA_MAX: usize = 4 * 1024;

fn plain(field: &str, value: &str) -> Result<(), ProvisionError> {
    let ok = !value.is_empty()
        && value.len() <= 512
        && value
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\' && c != '\'');
    if ok {
        Ok(())
    } else {
        Err(ProvisionError::InvalidRequest(format!(
            "{field} cannot be rendered into enroll.toml"
        )))
    }
}

/// `https://<host>…`, or `http://127.0.0.1[:port][/…]` exactly (no userinfo, no look-alike host).
fn platform_url_ok(url: &str) -> bool {
    let (scheme_ok, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if scheme_ok {
        return true;
    }
    let host = authority.split(':').next().unwrap_or_default();
    let port_ok = authority
        .split_once(':')
        .is_none_or(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    host == "127.0.0.1" && port_ok
}

/// `enroll.toml` (IA §2.3): `platform_url` (the caller's public enrollment base), `instance_id`,
/// `token`, `mode`. Refuses a value that would need quoting rules (none of these ever does).
///
/// # Errors
/// [`ProvisionError::InvalidRequest`] for a value outside printable ASCII without quotes.
pub fn enroll_toml(
    platform_url: &str,
    instance_id: &str,
    token: &SecretString,
    mode: &str,
) -> Result<SecretString, ProvisionError> {
    plain("platform_url", platform_url)?;
    plain("instance_id", instance_id)?;
    plain("token", token.expose())?;
    plain("mode", mode)?;
    if !platform_url_ok(platform_url) {
        return Err(ProvisionError::InvalidRequest(
            "platform_url must be https (plain http only to 127.0.0.1 for tests)".into(),
        ));
    }
    Ok(SecretString::new(format!(
        "platform_url = \"{platform_url}\"\ninstance_id = \"{instance_id}\"\ntoken = \"{}\"\nmode = \"{mode}\"\n",
        token.expose()
    )))
}

/// The cloud-init user-data of PS §5.1 around `enroll.toml`, at most [`USER_DATA_MAX`] bytes.
///
/// # Errors
/// [`ProvisionError::InvalidRequest`] when the hostname is not `ag-…` or the document is too big.
pub fn user_data(hostname: &str, enroll: &SecretString) -> Result<UserData, ProvisionError> {
    let ok_host = hostname.starts_with("ag-")
        && hostname.len() <= 63
        && hostname
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok_host {
        return Err(ProvisionError::InvalidRequest(format!(
            "hostname `{hostname}` is not ag-<short10>"
        )));
    }
    let mut doc = format!(
        "#cloud-config\n# ever-agent user-data v1. Contains no secret except a single-use, 15-minute enrollment token.\nhostname: {hostname}\npreserve_hostname: false\nssh_pwauth: false\ndisable_root: true\npackage_update: false\npackage_upgrade: false\nwrite_files:\n  - path: {ENROLL_TOML_PATH}\n    owner: root:root\n    permissions: \"0600\"\n    content: |\n"
    );
    for line in enroll.expose().lines() {
        doc.push_str("      ");
        doc.push_str(line);
        doc.push('\n');
    }
    if doc.len() > USER_DATA_MAX {
        return Err(ProvisionError::InvalidRequest(format!(
            "user-data is {} bytes, the limit is {USER_DATA_MAX}",
            doc.len()
        )));
    }
    Ok(UserData(doc))
}

#[cfg(test)]
mod tests {
    use super::{ENROLL_TOML_PATH, enroll_toml, user_data};
    use crate::SecretString;

    #[test]
    fn the_document_is_ps_5_1() {
        let token = SecretString::new("etie_abc-DEF_123".into());
        let toml = enroll_toml(
            "https://ops-instance.ever.co",
            "ins_01J",
            &token,
            "production",
        )
        .unwrap();
        assert_eq!(
            toml.expose(),
            "platform_url = \"https://ops-instance.ever.co\"\ninstance_id = \"ins_01J\"\ntoken = \"etie_abc-DEF_123\"\nmode = \"production\"\n"
        );
        let ud = user_data("ag-m1n0p5k7az", &toml).unwrap();
        assert!(ud.0.starts_with("#cloud-config\n"));
        assert!(ud.0.contains(&format!("  - path: {ENROLL_TOML_PATH}\n")));
        assert!(ud.0.contains("      token = \"etie_abc-DEF_123\"\n"));
        assert!(ud.0.contains("ssh_pwauth: false\n"));
        assert!(
            !format!("{ud:?}").contains("etie_"),
            "Debug never shows the token"
        );
        assert!(!format!("{toml:?}").contains("etie_"));
    }

    #[test]
    fn unsafe_values_are_refused() {
        let token = SecretString::new("etie_x".into());
        assert!(enroll_toml("https://x", "ins\"1", &token, "production").is_err());
        assert!(enroll_toml("http://evil", "ins1", &token, "production").is_err());
        assert!(enroll_toml("http://127.0.0.1.evil.com", "ins1", &token, "production").is_err());
        assert!(enroll_toml("http://127.0.0.1@evil.com", "ins1", &token, "production").is_err());
        assert!(enroll_toml("https://user@evil.com", "ins1", &token, "production").is_err());
        assert!(enroll_toml("http://127.0.0.1:8080/x", "ins1", &token, "production").is_ok());
        assert!(
            enroll_toml(
                "https://x",
                "ins1",
                &SecretString::new("a\nb".into()),
                "trial"
            )
            .is_err()
        );
        let toml = enroll_toml("https://x", "ins1", &token, "eval").unwrap();
        assert!(user_data("server-1", &toml).is_err());
        assert!(user_data("ag-Upper", &toml).is_err());
    }
}
