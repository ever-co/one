//! `login-github` — Sign in with GitHub (OAuth app; GitHub Enterprise via `web_base` / `api_base`).
//!
//! A manifest and a preset; [`LoginPlugin`] does the rest. Credentials: plugin config
//! `{"client_id", "client_secret"}` or `ONE_LOGIN_GITHUB_CLIENT_ID` / `…_CLIENT_SECRET`.
//! Without them the plugin starts dormant (no button).

use ever_one_oauth::login::{LoginPlugin, Preset, StaticProfile};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("login-github"),
    name: "Sign in with GitHub",
    version: "0.1.0",
    description: "Sign in with GitHub (OAuth app; GitHub Enterprise via `web_base` / `api_base`).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["github.com", "api.github.com"],
    env: &[
        "ONE_LOGIN_GITHUB_CLIENT_ID",
        "ONE_LOGIN_GITHUB_CLIENT_SECRET",
        "ONE_LOGIN_GITHUB_ISSUER",
    ],
    storage: &[],
};

/// The preset.
pub const PRESET: Preset = Preset::Static {
    id: "github",
    label: "GitHub",
    authorize: "https://github.com/login/oauth/authorize",
    token: "https://github.com/login/oauth/access_token",
    scopes: &["read:user", "user:email"],
    profile: StaticProfile::GitHub,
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
