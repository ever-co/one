//! `login-ever-id` — Sign in with Ever ID (ZITADEL at auth.ever.co).
//!
//! A manifest and a preset; [`LoginPlugin`] does the rest. Credentials: plugin config
//! `{"client_id", "client_secret"}` or `ONE_LOGIN_EVER_ID_CLIENT_ID` / `…_CLIENT_SECRET`; the
//! issuer defaults to production (`https://auth.ever.co`), and dev and stage set
//! `ONE_LOGIN_EVER_ID_ISSUER=https://auth-stage.ever.co`. Without credentials the plugin starts
//! dormant (no button). Callback: `<ONE_PUBLIC_URL>/v1/auth/oauth/ever-id/callback`.

use ever_one_oauth::login::{LoginPlugin, Preset};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("login-ever-id"),
    name: "Sign in with Ever ID",
    version: "0.1.0",
    description: "Sign in with Ever ID (ZITADEL at auth.ever.co).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["auth.ever.co", "auth-stage.ever.co"],
    env: &[
        "ONE_LOGIN_EVER_ID_CLIENT_ID",
        "ONE_LOGIN_EVER_ID_CLIENT_SECRET",
        "ONE_LOGIN_EVER_ID_ISSUER",
    ],
    storage: &[],
};

/// The preset.
pub const PRESET: Preset = Preset::Discover {
    id: "ever-id",
    label: "Ever ID",
    default_issuer: Some("https://auth.ever.co"),
};

/// The plugin.
#[must_use]
pub const fn plugin() -> LoginPlugin {
    LoginPlugin::new(&MANIFEST, PRESET)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_manifest_is_valid() {
        let plugin = super::plugin();
        assert!(
            plugin
                .env_names()
                .iter()
                .all(|n| super::MANIFEST.env.contains(&n.as_str())),
            "the credentials' variables are declared"
        );
        assert!(super::MANIFEST.id.is_valid());
        assert_ne!(super::MANIFEST.outbound_hosts, [] as [&str; 0]);
    }

    #[test]
    fn it_is_ever_id_at_auth_ever_co() {
        let plugin = super::plugin();
        assert_eq!(plugin.provider_id(), "ever-id", "the callback path segment");
        assert_eq!(
            plugin.env_names(),
            [
                "ONE_LOGIN_EVER_ID_CLIENT_ID",
                "ONE_LOGIN_EVER_ID_CLIENT_SECRET",
                "ONE_LOGIN_EVER_ID_ISSUER",
            ]
        );
        let ever_one_oauth::login::Preset::Discover {
            label,
            default_issuer,
            ..
        } = super::PRESET
        else {
            unreachable!("an OIDC preset")
        };
        assert_eq!(label, "Ever ID");
        let issuer = default_issuer.unwrap_or_default();
        assert_eq!(issuer, "https://auth.ever.co", "production by default");
        // Both instances: production, and stage (which serves dev and stage).
        for host in ["auth.ever.co", "auth-stage.ever.co"] {
            assert!(super::MANIFEST.outbound_hosts.contains(&host), "{host}");
        }
    }
}
