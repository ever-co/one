//! `login-facebook` — Sign in with Facebook (Graph API).
//!
//! A manifest and a preset; [`LoginPlugin`] does the rest. Credentials: plugin config
//! `{"client_id", "client_secret"}` or `ONE_LOGIN_FACEBOOK_CLIENT_ID` / `…_CLIENT_SECRET`.
//! Without them the plugin starts dormant (no button).

use ever_one_oauth::login::{LoginPlugin, Preset, StaticProfile};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("login-facebook"),
    name: "Sign in with Facebook",
    version: "0.1.0",
    description: "Sign in with Facebook (Graph API).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["www.facebook.com", "graph.facebook.com"],
    env: &[
        "ONE_LOGIN_FACEBOOK_CLIENT_ID",
        "ONE_LOGIN_FACEBOOK_CLIENT_SECRET",
        "ONE_LOGIN_FACEBOOK_ISSUER",
    ],
    storage: &[],
};

/// The preset.
pub const PRESET: Preset = Preset::Static {
    id: "facebook",
    label: "Facebook",
    authorize: "https://www.facebook.com/v19.0/dialog/oauth",
    token: "https://graph.facebook.com/v19.0/oauth/access_token",
    scopes: &["email", "public_profile"],
    profile: StaticProfile::Facebook,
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
