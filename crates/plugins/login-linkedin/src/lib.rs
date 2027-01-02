//! `login-linkedin` — Sign in with LinkedIn (OpenID Connect).
//!
//! A manifest and a preset; [`LoginPlugin`] does the rest. Credentials: plugin config
//! `{"client_id", "client_secret"}` or `ONE_LOGIN_LINKEDIN_CLIENT_ID` / `…_CLIENT_SECRET`.
//! Without them the plugin starts dormant (no button).

use ever_one_oauth::login::{LoginPlugin, Preset, StaticProfile};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("login-linkedin"),
    name: "Sign in with LinkedIn",
    version: "0.1.0",
    description: "Sign in with LinkedIn (OpenID Connect).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["www.linkedin.com", "api.linkedin.com"],
    env: &[
        "ONE_LOGIN_LINKEDIN_CLIENT_ID",
        "ONE_LOGIN_LINKEDIN_CLIENT_SECRET",
        "ONE_LOGIN_LINKEDIN_ISSUER",
    ],
    storage: &[],
};

/// The preset.
pub const PRESET: Preset = Preset::Static {
    id: "linkedin",
    label: "LinkedIn",
    authorize: "https://www.linkedin.com/oauth/v2/authorization",
    token: "https://www.linkedin.com/oauth/v2/accessToken",
    scopes: &["openid", "profile", "email"],
    profile: StaticProfile::Userinfo("https://api.linkedin.com/v2/userinfo"),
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
