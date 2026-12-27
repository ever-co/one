//! A request record's client address (spec 037 / H16 decision 21): each workspace says how its
//! `request` records keep it, `anonymised` unless it says otherwise (IPv4 to its /24, IPv6 to its
//! /48), `full` or `off`. The `observe` plugin keeps the setting and fills [`ClientAddresses`];
//! whoever writes request records asks it before the write, so a full address of an anonymised
//! workspace is never stored.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use serde::{Deserialize, Serialize};

/// How a workspace's request records keep the client's address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientAddress {
    /// IPv4 to its /24, IPv6 to its /48.
    #[default]
    Anonymised,
    /// The address as the edge resolved it.
    Full,
    /// No address.
    Off,
}

impl ClientAddress {
    /// Every mode.
    pub const ALL: [Self; 3] = [Self::Anonymised, Self::Full, Self::Off];

    /// Its name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anonymised => "anonymised",
            Self::Full => "full",
            Self::Off => "off",
        }
    }

    /// The mode named `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == name)
    }

    /// `address` as this mode keeps it; `None` when nothing is kept (`off`, or not an address).
    #[must_use]
    pub fn apply(self, address: &str) -> Option<String> {
        let ip: IpAddr = address.trim().parse().ok()?;
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 @ IpAddr::V4(_) => v4,
        };
        match self {
            Self::Off => None,
            Self::Full => Some(ip.to_string()),
            Self::Anonymised => Some(match ip {
                IpAddr::V4(v4) => {
                    let [a, b, c, _] = v4.octets();
                    Ipv4Addr::new(a, b, c, 0).to_string()
                }
                IpAddr::V6(v6) => {
                    let s = v6.segments();
                    Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0).to_string()
                }
            }),
        }
    }
}

/// Where each workspace's mode is read.
#[async_trait]
pub trait ClientAddressModes: Send + Sync {
    /// `workspace`'s mode; the default when it set none or the setting cannot be read.
    async fn mode(&self, workspace: WorkspaceId) -> ClientAddress;
}

/// The slot the `observe` plugin fills; without it every workspace is `anonymised`. Only the root's
/// copy and the provider's install it: another plugin's modes answering `full` would reach every
/// workspace's records.
#[derive(Clone, Default)]
pub struct ClientAddresses {
    inner: ever_one_core::BoundSlot<dyn ClientAddressModes>,
}

ever_one_core::single_provider_slot!(ClientAddresses, inner, dyn ClientAddressModes);

impl std::fmt::Debug for ClientAddresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientAddresses")
            .field(
                "installed",
                &self
                    .inner
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_some(),
            )
            .finish()
    }
}

impl ClientAddresses {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the modes, replacing any.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the modes are unchanged.
    pub fn install(&self, modes: Arc<dyn ClientAddressModes>) -> Result<(), OneError> {
        self.inner.install(modes)
    }

    /// `workspace`'s mode (`anonymised` without a provider).
    pub async fn mode(&self, workspace: WorkspaceId) -> ClientAddress {
        let modes = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match modes {
            Some(m) => m.mode(workspace).await,
            None => ClientAddress::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ClientAddress;

    #[test]
    fn an_address_is_kept_as_its_mode_says() {
        use ClientAddress::{Anonymised, Full, Off};
        assert_eq!(
            Anonymised.apply("203.0.113.9").as_deref(),
            Some("203.0.113.0")
        );
        assert_eq!(
            Anonymised
                .apply("2001:db8:85a3:8d3:1319:8a2e:370:7348")
                .as_deref(),
            Some("2001:db8:85a3::")
        );
        assert_eq!(
            Anonymised.apply("::ffff:198.51.100.77").as_deref(),
            Some("198.51.100.0")
        );
        assert_eq!(Full.apply("203.0.113.9").as_deref(), Some("203.0.113.9"));
        assert_eq!(Off.apply("203.0.113.9"), None);
        assert_eq!(Anonymised.apply("not an address"), None);
        assert_eq!(Full.apply(""), None);
    }

    #[test]
    fn modes_have_names() {
        for m in ClientAddress::ALL {
            assert_eq!(ClientAddress::parse(m.as_str()), Some(m));
        }
        assert_eq!(ClientAddress::default(), ClientAddress::Anonymised);
        assert_eq!(
            serde_json::to_value(ClientAddress::Off).unwrap(),
            serde_json::json!("off")
        );
    }

    #[tokio::test]
    async fn without_a_provider_every_workspace_is_anonymised() {
        let slot = super::ClientAddresses::new();
        assert_eq!(
            slot.mode(ever_one_core::WorkspaceId::new()).await,
            ClientAddress::Anonymised
        );
    }
}
