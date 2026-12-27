//! Provisioner v1's settings (spec 018 §3) and the identity dependencies they build.

use std::sync::Arc;

use rust_decimal::Decimal;
use serde::Deserialize;

use crate::identity::InstanceCa;
use crate::{bao, tailscale};

/// The Instance CA (`provisioner.instance_ca`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceCaSettings {
    /// The CA certificate (PEM file).
    pub cert_file: String,
    /// Its key (PEM file; keep it on the provisioner's host only).
    pub key_file: String,
    /// Certificate life, days (IA C1: 7, at most 7).
    #[serde(default = "seven")]
    pub cert_days: u32,
}

const fn seven() -> u32 {
    7
}

/// The secrets backend (`provisioner.bao`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum BaoSettings {
    /// OpenBao over HTTP.
    Openbao {
        /// `https://bao.example:8200`.
        addr: String,
        /// The variable holding the provisioner's token.
        token_env: String,
        /// The cert-auth mount (default `cert`).
        #[serde(default = "cert")]
        cert_mount: String,
        /// The instances' KV v2 mount (default `kv-instances`).
        #[serde(default = "kv")]
        kv_mount: String,
        /// The KV v2 mount of the archive identities (spec 019 decision 18; default `kv`).
        #[serde(default = "archive_mount")]
        archive_mount: String,
        /// Their path under it (default `ever-one/<env>/archive-identities`); no instance role and no
        /// caller may read it.
        #[serde(default)]
        archive_path: Option<String>,
    },
    /// In process memory (tests and the local stack; needs `allow_memory_identity`).
    Memory,
}

fn cert() -> String {
    "cert".to_owned()
}

fn kv() -> String {
    "kv-instances".to_owned()
}

fn archive_mount() -> String {
    "kv".to_owned()
}

/// The tailnet (`provisioner.tailnet`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum TailnetSettings {
    /// The Tailscale API v2 with an OAuth client.
    Tailscale {
        /// Default `https://api.tailscale.com`.
        #[serde(default = "tailscale_api")]
        api_url: String,
        /// The tailnet name.
        tailnet: String,
        /// The variable holding the OAuth client id.
        client_id_env: String,
        /// The variable holding the OAuth client secret.
        client_secret_env: String,
    },
    /// In process memory (tests and the local stack; needs `allow_memory_identity`).
    Memory,
}

fn tailscale_api() -> String {
    "https://api.tailscale.com".to_owned()
}

/// What `:issue-identity` tells the machine (PS §5.4: tailnet names).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EndpointSettings {
    /// The secrets edge.
    pub bao_edge: String,
    /// The inference gateway.
    pub inference: String,
    /// Log shipping.
    pub loki: String,
}

/// The identity dependencies, built at boot.
#[derive(Default)]
pub(crate) struct Identity {
    pub(crate) ca: Option<InstanceCa>,
    pub(crate) bao: Option<Arc<dyn bao::Bao>>,
    pub(crate) tailnet: Option<Arc<dyn tailscale::Tailnet>>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("ca", &self.ca.is_some())
            .field("bao", &self.bao.is_some())
            .field("tailnet", &self.tailnet.is_some())
            .finish()
    }
}

impl Identity {
    /// Builds what the settings name (files are read here: a bad CA fails the boot by name).
    pub(crate) fn build(
        settings: &crate::Settings,
        http: &reqwest::Client,
    ) -> Result<Self, String> {
        let ca = match &settings.instance_ca {
            Some(c) => {
                let cert = std::fs::read_to_string(&c.cert_file)
                    .map_err(|e| format!("instance_ca.cert_file: {e}"))?;
                let key = std::fs::read_to_string(&c.key_file)
                    .map_err(|e| format!("instance_ca.key_file: {e}"))?;
                Some(InstanceCa::new(&cert, &key, c.cert_days)?)
            }
            None => None,
        };
        let bao: Option<Arc<dyn bao::Bao>> = match &settings.bao {
            Some(BaoSettings::Openbao {
                addr,
                token_env,
                cert_mount,
                kv_mount,
                archive_mount,
                archive_path,
            }) => Some(Arc::new(
                bao::OpenBao::new(http.clone(), addr, token_env, cert_mount, kv_mount)
                    .with_archive(
                        archive_mount,
                        &archive_path.clone().unwrap_or_else(|| {
                            format!("ever-one/{}/archive-identities", settings.env)
                        }),
                    ),
            )),
            Some(BaoSettings::Memory) => Some(Arc::new(bao::MemoryBao)),
            None => None,
        };
        let tailnet: Option<Arc<dyn tailscale::Tailnet>> = match &settings.tailnet {
            Some(TailnetSettings::Tailscale {
                api_url,
                tailnet,
                client_id_env,
                client_secret_env,
            }) => Some(Arc::new(tailscale::TailscaleApi::new(
                http.clone(),
                api_url,
                tailnet,
                client_id_env,
                client_secret_env,
            ))),
            Some(TailnetSettings::Memory) => Some(Arc::new(tailscale::MemoryTailnet)),
            None => None,
        };
        Ok(Self { ca, bao, tailnet })
    }
}

/// Checks v1's settings (called from `Settings::parse`).
pub(crate) fn check(settings: &crate::Settings) -> Result<(), String> {
    let memory = matches!(settings.bao, Some(BaoSettings::Memory))
        || matches!(settings.tailnet, Some(TailnetSettings::Memory));
    if memory && !settings.allow_memory_identity {
        return Err(
            "bao / tailnet `memory` keep identity material in process memory: set allow_memory_identity (tests and the local stack only)"
                .to_owned(),
        );
    }
    if settings
        .instance_ca
        .as_ref()
        .is_some_and(|c| c.cert_days == 0 || c.cert_days > 7)
    {
        return Err("instance_ca.cert_days is 1–7 (IA C1)".to_owned());
    }
    for (name, v) in [
        ("hibernate_after_s", settings.hibernate_after_s),
        ("reconcile_interval_s", settings.reconcile_interval_s),
        ("ready_timeout_s", settings.ready_timeout_s),
        ("cost_accrue_interval_s", settings.cost_accrue_interval_s),
    ] {
        if v == 0 {
            return Err(format!("{name} must be positive"));
        }
    }
    if settings.fx_eur_usd.is_some_and(|f| f <= Decimal::ZERO) {
        return Err("fx_eur_usd must be positive".to_owned());
    }
    Ok(())
}

/// Seconds in 72 h (PS §7.1 Q-NEW-P1).
pub(crate) const fn hibernate_after() -> u64 {
    72 * 3600
}

pub(crate) const fn five_minutes() -> u64 {
    300
}

pub(crate) const fn one_minute() -> u64 {
    60
}

pub(crate) const fn thirty_minutes() -> u64 {
    1800
}

pub(crate) fn statement_key_env() -> String {
    "ONE_PROVISIONER_STATEMENT_KEY".to_owned()
}
