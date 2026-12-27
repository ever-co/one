//! A [`Connector`] for the kube-sandbox (`tools/kube-sandbox`), for the compute conformance
//! suite and other tests that need a real cluster (feature `testing`).
//!
//! It reads the sandbox's `sandbox.env` (the path in `KUBE_SANDBOX_ENV`), signs in with the
//! sandbox's service account, discovers the cluster once, and can cut the target off (every
//! call then answers `Unreachable`) and connect it again, as the suite's
//! `unreachable_is_paused_not_failed` asks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_deploy_api::workload::ImageRef;
use ever_one_deploy_api::workload_target::{
    Capabilities, TargetError, TargetHealth, TargetKind, TargetRow,
};
use ever_one_k8s_apply::Client;
use ever_one_k8s_apply::kubeconfig::parse_hardened;

use crate::adapter::{ClusterSettings, Connected, Connector};
use crate::{connection, discover};

/// The sandbox, as `up.sh` wrote it down.
#[derive(Debug, Clone)]
pub struct Sandbox {
    env: BTreeMap<String, String>,
    capabilities: Capabilities,
    routes: ever_one_k8s_render::routes::RouteApi,
    tls: ever_one_k8s_render::tls::Tls,
    cut: Arc<Mutex<BTreeSet<String>>>,
    client: Client,
    quota: bool,
}

impl Sandbox {
    /// The sandbox named by `KUBE_SANDBOX_ENV`, discovered; `None` when the variable is unset.
    ///
    /// # Panics
    /// When the variable names a file that is not a running sandbox's.
    #[allow(
        clippy::missing_panics_doc,
        clippy::expect_used,
        reason = "a test helper"
    )]
    pub async fn from_env() -> Option<Self> {
        let path = std::env::var("KUBE_SANDBOX_ENV").ok()?;
        let text = std::fs::read_to_string(&path).expect("the sandbox's sandbox.env");
        let env: BTreeMap<String, String> = text
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.trim_matches('"').to_owned()))
            .collect();
        let ca = std::fs::read_to_string(&env["KUBE_SANDBOX_CA_FILE"]).expect("the sandbox's CA");
        let token = std::fs::read_to_string(&env["KUBE_SANDBOX_TOKEN_FILE"]).expect("its token");
        let kubeconfig = format!(
            "apiVersion: v1\nkind: Config\ncontexts:\n- name: s\n  context: {{cluster: s, user: u}}\n\
             clusters:\n- name: s\n  cluster:\n    server: {}\n    certificate-authority-data: {}\n\
             users:\n- name: u\n  user:\n    token: {}\n",
            env["KUBE_SANDBOX_API_SERVER"],
            base64::engine::general_purpose::STANDARD.encode(ca),
            token.trim()
        );
        let access = parse_hardened(&kubeconfig, None).expect("a usable kubeconfig");
        let pinned = connection::pin(&access, true)
            .await
            .expect("the sandbox's address");
        let client = connection::client(&pinned, &access.credential, Duration::from_secs(30))
            .expect("a client");
        let facts = discover::discover(&client)
            .await
            .expect("the sandbox answers");
        let capabilities = discover::capabilities(&facts, None, None, false);
        let routes = facts.routes(None, None, None);
        // With the sandbox's test ACME server, routes get certificates from a namespaced issuer.
        let acme = env
            .get("KUBE_SANDBOX_ACME_SERVER")
            .map(|server| crate::AcmeSettings {
                server: server.clone(),
                email: "sandbox@routes.test".to_owned(),
                ca_pem: env
                    .get("KUBE_SANDBOX_ACME_CA_FILE")
                    .map(|f| std::fs::read_to_string(f).expect("the test ACME server's CA")),
            });
        let tls = connection::tls_of(
            "cert-manager",
            None,
            facts.operators.iter().any(|o| o == "cert-manager"),
            acme.as_ref(),
        );
        Some(Self {
            env,
            capabilities,
            routes,
            tls,
            cut: Arc::new(Mutex::new(BTreeSet::new())),
            client,
            quota: false,
        })
    }

    /// A target row for this sandbox, with what discovery found.
    #[must_use]
    pub fn target(&self, id: &str) -> TargetRow {
        let mut row = TargetRow::new(id, TargetKind::Kubernetes, "kube-sandbox");
        row.capabilities = self.capabilities.clone();
        row.health = TargetHealth::Healthy;
        row
    }

    /// The two builds of the conformance image the sandbox's registry holds.
    #[must_use]
    pub fn images(&self) -> (ImageRef, ImageRef) {
        let image = |digest: &str| ImageRef {
            registry: self.env["KUBE_SANDBOX_REGISTRY"].clone(),
            repository: self.env["KUBE_SANDBOX_IMAGE_REPOSITORY"].clone(),
            digest: digest.to_owned(),
        };
        (
            image(&self.env["KUBE_SANDBOX_IMAGE_V1"]),
            image(&self.env["KUBE_SANDBOX_IMAGE_V2"]),
        )
    }

    /// Cuts one target off, or connects it again (other targets of the sandbox stay reachable).
    pub fn set_reachable(&self, target: &str, reachable: bool) {
        let mut cut = self.cut.lock().unwrap_or_else(PoisonError::into_inner);
        if reachable {
            cut.remove(target);
        } else {
            cut.insert(target.to_owned());
        }
    }

    /// The domain whose every host reaches the sandbox's ingress controller from inside the
    /// cluster (`routes.test`), when the sandbox has one.
    #[must_use]
    pub fn route_domain(&self) -> Option<&str> {
        self.env
            .get("KUBE_SANDBOX_ROUTE_DOMAIN")
            .map(String::as_str)
    }

    /// How routes get TLS on the sandbox.
    #[must_use]
    pub const fn tls(&self) -> &ever_one_k8s_render::tls::Tls {
        &self.tls
    }

    /// Makes routes get TLS as `tls` says through this connector (a test's control).
    pub fn set_tls(&mut self, tls: ever_one_k8s_render::tls::Tls) {
        self.tls = tls;
    }

    /// Keeps each namespace's `ResourceQuota` through this connector (off by default, so the
    /// other sandbox tests run as before; decision 12).
    pub fn set_quota(&mut self, quota: bool) {
        self.quota = quota;
    }

    /// The sandbox's own client (cluster-admin), for a test's checks.
    #[must_use]
    pub fn admin(&self) -> &Client {
        &self.client
    }
}

#[async_trait]
impl Connector for Sandbox {
    async fn connect(&self, target: &TargetRow) -> Result<Connected, TargetError> {
        if self
            .cut
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&target.id)
        {
            return Err(TargetError::Unreachable(
                "the sandbox is cut off for this test".into(),
            ));
        }
        Ok(Connected {
            client: self.client.clone(),
            settings: ClusterSettings {
                limit_range: true,
                quota: self.quota,
                route_api: self.routes.clone(),
                // The sandbox's ingress controller (tools/kube-sandbox/addons/traefik.yaml).
                ingress_namespaces: vec!["traefik".to_owned()],
                tls: self.tls.clone(),
                ..ClusterSettings::default()
            },
        })
    }
}
