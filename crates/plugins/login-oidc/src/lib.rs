//! `login-oidc` — Sign in with any OpenID Connect issuer — defaults to "Sign in with Rauthy" (Rauthy at auth.ever.co).
//!
//! A manifest and a preset; [`LoginPlugin`] does the rest. Credentials: plugin config
//! `{"client_id", "client_secret"}` or `ONE_LOGIN_RAUTHY_CLIENT_ID` / `…_CLIENT_SECRET`.
//! Without them the plugin starts dormant (no button).

use ever_one_oauth::login::{LoginPlugin, Preset};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("login-oidc"),
    name: "Sign in with Rauthy",
    version: "0.1.0",
    description: "Sign in with any OpenID Connect issuer — defaults to 'Sign in with Rauthy' (Rauthy at auth.ever.co).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["auth.ever.co"],
    env: &[
        "ONE_LOGIN_RAUTHY_CLIENT_ID",
        "ONE_LOGIN_RAUTHY_CLIENT_SECRET",
        "ONE_LOGIN_RAUTHY_ISSUER",
    ],
    storage: &[],
};

/// The preset.
pub const PRESET: Preset = Preset::Discover {
    id: "rauthy",
    label: "Rauthy",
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
}
