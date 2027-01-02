//! `login-google` — Sign in with Google (OpenID Connect).
//!
//! A manifest and a preset; [`LoginPlugin`] does the rest. Credentials: plugin config
//! `{"client_id", "client_secret"}` or `ONE_LOGIN_GOOGLE_CLIENT_ID` / `…_CLIENT_SECRET`.
//! Without them the plugin starts dormant (no button).

use ever_one_oauth::login::{LoginPlugin, Preset, StaticProfile};
use ever_one_plugin_api::{Capability, PluginId, PluginManifest};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("login-google"),
    name: "Sign in with Google",
    version: "0.1.0",
    description: "Sign in with Google (OpenID Connect).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &[
        "accounts.google.com",
        "oauth2.googleapis.com",
        "openidconnect.googleapis.com",
    ],
    env: &[
        "ONE_LOGIN_GOOGLE_CLIENT_ID",
        "ONE_LOGIN_GOOGLE_CLIENT_SECRET",
        "ONE_LOGIN_GOOGLE_ISSUER",
    ],
    storage: &[],
};

/// The preset.
pub const PRESET: Preset = Preset::Static {
    id: "google",
    label: "Google",
    authorize: "https://accounts.google.com/o/oauth2/v2/auth",
    token: "https://oauth2.googleapis.com/token",
    scopes: &["openid", "email", "profile"],
    profile: StaticProfile::Userinfo("https://openidconnect.googleapis.com/v1/userinfo"),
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
