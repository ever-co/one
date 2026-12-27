//! The certificate asks (spec 027 / H06 decision 10a; A-H06-12): a node hands One the
//! certificates its edge obtained (`edge.certificate`) and takes back those One keeps
//! (`edge.certificates`), so a replaced node orders nothing again and a renewal on one node
//! reaches the others serving the host.
//!
//! **A node hands and takes only its own hosts' certificates:** the host must be answered (as its
//! generated host or a bound domain) by a resource placed on this server's node target, in the
//! environment the name belongs to. A key travels only in the asking node's link (an ask's answer
//! is never kept) and is kept by `domains`, sealed.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_edge_api::kept::{Fetch, Fetched, Kept};
use ever_one_edge_api::{EdgeNames, HostOwner, IssuedCertificate};
use ever_one_node_proto::command::{ErrorCode, Outcome};
use ever_one_node_proto::runtime::{CertificateAnswer, CertificateAsk};
use ever_one_resources_api::slots::ResourceSpecs;
use serde_json::Value;

/// The most hosts one `edge.certificates` asks for.
const MAX_HOSTS: usize = 1000;

/// What the asks need: the resources' placement, their releases and the names.
pub(crate) struct Certificates {
    /// The resources (their workspace, environment and placement).
    pub(crate) specs: ResourceSpecs,
    /// The targets (a node target's server).
    pub(crate) directory: TargetDirectory,
    /// The names and the certificate store (`domains`).
    pub(crate) names: EdgeNames,
}

impl Certificates {
    /// The owner of `host` whose resource runs on `server`, if any.
    async fn here(
        &self,
        server: &str,
        host: &str,
    ) -> Result<Option<HostOwner>, ever_one_core::OneError> {
        for owner in self.names.owners_of(host).await? {
            let placed =
                crate::status::placed_on(&self.specs, &self.directory, server, &owner.resource)
                    .await?;
            if placed.is_some_and(|s| {
                s.workspace == owner.workspace && s.environment_id == owner.environment
            }) {
                return Ok(Some(owner));
            }
        }
        Ok(None)
    }
}

fn failed(e: &ever_one_core::OneError) -> Outcome {
    match e {
        ever_one_core::OneError::Invalid(m) => Outcome::error(ErrorCode::INVALID, m.clone()),
        other => Outcome::error(ErrorCode::FAILED, other.to_string()),
    }
}

/// `certificate.value` (spec H06 decision 10c): the certificate a process file holds,
/// before the process starts. Only for a resource running on the asking server that One recorded
/// as taking the host's certificate (from the workload it applied there, never from what the
/// node says); the certificate is the one One holds for it (the installation's wildcards on a
/// platform node only).
pub(crate) struct Deliver(pub(crate) Arc<Certificates>);

impl Deliver {
    async fn value(
        &self,
        server: &str,
        ask: &CertificateAsk,
    ) -> Result<CertificateAnswer, (&'static str, String)> {
        let failed = |e: ever_one_core::OneError| (ErrorCode::FAILED, e.to_string());
        let resource = ask.resource.split('@').next().unwrap_or_default();
        let snapshot = crate::status::placed_on(&self.0.specs, &self.0.directory, server, resource)
            .await
            .map_err(failed)?
            .filter(|s| s.workspace.to_string() == ask.workspace)
            .ok_or_else(|| {
                (
                    ErrorCode::FORBIDDEN,
                    format!("`{resource}` does not run on this server"),
                )
            })?;
        let host = ask.host.trim().to_ascii_lowercase();
        let takes = self
            .0
            .names
            .delivers(
                snapshot.workspace,
                &snapshot.environment_id,
                resource,
                &host,
            )
            .await
            .map_err(failed)?;
        if !takes {
            return Err((
                ErrorCode::FORBIDDEN,
                format!("`{resource}` takes no certificate of {host} on this server"),
            ));
        }
        let platform = match &snapshot.placement {
            Some(p) => self
                .0
                .directory
                .resolve(&p.target)
                .await
                .map_err(failed)?
                .is_some_and(|t| t.workspace.is_none()),
            None => false,
        };
        // A certificate a plugin put for this resource first, else the one One serves.
        let provided = self
            .0
            .names
            .for_files(
                snapshot.workspace,
                resource,
                std::slice::from_ref(&host),
                platform,
            )
            .await
            .map_err(failed)?;
        let found = provided
            .into_iter()
            .find(|c| c.hosts.contains(&host))
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    format!("no-certificate: {host}: One holds no certificate for it"),
                )
            })?;
        Ok(CertificateAnswer {
            chain_pem: found.chain_pem,
            key_pem: found.key_pem,
        })
    }
}

#[async_trait]
impl ever_one_node_proto::AskHandler for Deliver {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(ask) = serde_json::from_value::<CertificateAsk>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "a `certificate.value` names a workspace, a resource, a process and a host",
            );
        };
        match self.value(server, &ask).await {
            Ok(answer) => Outcome::Ok {
                value: serde_json::to_value(answer).unwrap_or(Value::Null),
            },
            Err((code, message)) => Outcome::error(code, message),
        }
    }
}

/// `edge.certificate`: keeps a certificate the node's edge obtained.
pub(crate) struct Keep(pub(crate) Arc<Certificates>);

#[async_trait]
impl ever_one_node_proto::AskHandler for Keep {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(certificate) = serde_json::from_value::<IssuedCertificate>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "an `edge.certificate` carries a host, its chain and its key",
            );
        };
        let host = certificate.host.trim().to_ascii_lowercase();
        let owner = match self.0.here(server, &host).await {
            Ok(Some(owner)) => owner,
            Ok(None) => {
                return Outcome::error(
                    ErrorCode::FORBIDDEN,
                    format!("no resource on this server answers {host}"),
                );
            }
            Err(e) => return failed(&e),
        };
        match self.0.names.keep(&owner, &certificate).await {
            Ok(kept) => Outcome::Ok {
                value: serde_json::to_value(Kept { kept }).unwrap_or(Value::Null),
            },
            Err(e) => failed(&e),
        }
    }
}

/// `edge.certificates`: the kept certificates of the node's hosts that last longer than what it
/// holds. Hosts that are not the node's are left out without a word.
pub(crate) struct Take(pub(crate) Arc<Certificates>);

#[async_trait]
impl ever_one_node_proto::AskHandler for Take {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(fetch) = serde_json::from_value::<Fetch>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "an `edge.certificates` lists the hosts the node serves",
            );
        };
        if fetch.hosts.len() > MAX_HOSTS {
            return Outcome::error(
                ErrorCode::INVALID,
                format!("at most {MAX_HOSTS} hosts per ask"),
            );
        }
        let mut certificates = Vec::new();
        for held in &fetch.hosts {
            let host = held.host.trim().to_ascii_lowercase();
            let owner = match self.0.here(server, &host).await {
                Ok(Some(owner)) => owner,
                Ok(None) => continue,
                Err(e) => return failed(&e),
            };
            match self.0.names.kept(&owner, &host).await {
                Ok(Some(kept)) if held.not_after.is_none_or(|n| kept.not_after > n) => {
                    certificates.push(kept.certificate);
                }
                Ok(_) => {}
                Err(e) => return failed(&e),
            }
        }
        Outcome::Ok {
            value: serde_json::to_value(Fetched { certificates }).unwrap_or(Value::Null),
        }
    }
}
