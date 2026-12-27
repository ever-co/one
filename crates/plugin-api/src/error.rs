//! Plugin-facing errors.
//!
//! Separate from `OneError` on purpose: these describe failures of the *plugin protocol* — a
//! plugin misconfigured, a capability not declared, a lifecycle call made out of order. They are
//! programming and operator errors, not user errors, and the host reports them at boot where a
//! human can act on them.

use crate::manifest::Capability;

/// The result type for plugin-protocol operations.
pub type PluginResult<T> = core::result::Result<T, PluginError>;

/// A failure in the plugin protocol.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PluginError {
    /// The plugin tried to do something it never declared a capability for.
    #[error("plugin `{plugin}` requires capability {capability:?}, which it does not declare")]
    Forbidden {
        /// The offending plugin.
        plugin: String,
        /// The capability it needed.
        capability: Capability,
    },

    /// A lifecycle call arrived in the wrong state.
    #[error("plugin `{plugin}`: {detail}")]
    WrongState {
        /// The offending plugin.
        plugin: String,
        /// What was attempted, and from which state.
        detail: String,
    },

    /// Operator configuration is missing or invalid. Fails the whole boot: a half-configured
    /// plugin is worse than an absent one.
    #[error("plugin `{plugin}` configuration: {detail}")]
    Config {
        /// The offending plugin.
        plugin: String,
        /// What is wrong with the configuration.
        detail: String,
    },

    /// A dependency the plugin declared could not be resolved.
    #[error("plugin `{plugin}` requires service `{service}`, which no plugin provides")]
    MissingService {
        /// The offending plugin.
        plugin: String,
        /// The unresolved service.
        service: String,
    },

    /// The plugin's own initialisation failed.
    #[error("plugin `{plugin}` failed to start: {detail}")]
    Init {
        /// The offending plugin.
        plugin: String,
        /// What went wrong.
        detail: String,
    },
}

impl PluginError {
    /// Builds a [`PluginError::Config`].
    pub fn config(plugin: impl core::fmt::Display, detail: impl core::fmt::Display) -> Self {
        Self::Config {
            plugin: plugin.to_string(),
            detail: detail.to_string(),
        }
    }

    /// Builds a [`PluginError::Init`].
    pub fn init(plugin: impl core::fmt::Display, detail: impl core::fmt::Display) -> Self {
        Self::Init {
            plugin: plugin.to_string(),
            detail: detail.to_string(),
        }
    }
}
