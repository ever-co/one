//! What a plugin reads from the environment (rule R14): only what its manifest declares.
//!
//! A plugin never calls `std::env::var` itself (a test walks every plugin's source for it). It
//! asks here, naming itself: [`var`] answers for the names in [`PluginManifest::env`] and refuses
//! any other, so the manifest is the complete list of the secrets and settings a plugin can
//! see. A variable whose *name* the operator wrote into the plugin's own config (`token_env`,
//! `pass_env`) is the operator's grant, read with [`operator_named`].

use std::env::VarError;

use crate::PluginManifest;

/// A declared variable, as `std::env::var` would answer. A name the manifest does not declare
/// is refused as absent and logged (a bug in the plugin; in tests it panics).
///
/// # Errors
/// [`VarError::NotPresent`] when unset or undeclared; [`VarError::NotUnicode`] as std does.
pub fn var(manifest: &PluginManifest, name: &str) -> Result<String, VarError> {
    if !manifest.env.contains(&name) {
        tracing::error!(
            plugin = manifest.id.as_str(),
            name,
            "a plugin read an environment variable its manifest does not declare (refused)"
        );
        debug_assert!(
            false,
            "{} reads `{name}` without declaring it in its manifest's `env`",
            manifest.id.as_str()
        );
        return Err(VarError::NotPresent);
    }
    std::env::var(name)
}

/// A variable whose name comes from this plugin's config (`token_env` and the like). The
/// plugin's built-in default is declared in its manifest; any other name is one the operator
/// wrote into the config, and so the operator's grant. Never pass a literal here (a test checks).
///
/// # Errors
/// As `std::env::var`.
pub fn operator_named(manifest: &PluginManifest, name: &str) -> Result<String, VarError> {
    if !manifest.env.contains(&name) {
        tracing::debug!(
            plugin = manifest.id.as_str(),
            name,
            "reading an operator-named variable"
        );
    }
    std::env::var(name)
}

#[cfg(test)]
mod tests {
    use crate::{PluginId, PluginManifest};

    static READER: PluginManifest = PluginManifest {
        id: PluginId::new("reader"),
        name: "Reader",
        version: "0.1.0",
        description: "Reads one variable.",
        capabilities: &[],
        permissions: &[],
        outbound_hosts: &[],
        env: &["PATH"],
        storage: &[],
    };

    #[test]
    fn a_declared_name_reads_through() {
        assert_eq!(super::var(&READER, "PATH").ok(), std::env::var("PATH").ok());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "without declaring it")]
    fn an_undeclared_name_is_refused() {
        let _ = super::var(&READER, "HOME");
    }
}
