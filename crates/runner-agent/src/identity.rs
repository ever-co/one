//! The node's identity (spec 025 / H04 decisions 8, 8a, 14).
//!
//! - **A key that never leaves the node**: ECDSA P-256, generated here on first use.
//! - **A certificate for it** from the installation's node CA (30 days, renewed at two thirds):
//!   the agent sends a CSR with its server token (`POST /v1/compute/agent/certificate`) and
//!   presents the certificate in every `hello` with a proof of the key
//!   ([`ever_one_node_proto::identity::hello_message`]).
//! - **One's command key**, pinned from the same answer: once pinned, the agent runs no command
//!   that is not signed by it (A-H04-8).
//!
//! Kept in the agent's state directory (`identity/`, files 0600). Without a state directory the
//! identity lives in memory and is made again at the next start.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_node_proto::command::Command;
use ever_one_node_proto::identity::{command_message, hello_message};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use serde_json::{Value, json};

/// How a command stands against One's pinned command key ([`Identity::signer`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signer {
    /// Nothing is pinned yet: the command passes, and nobody this node can check signed it.
    Unpinned,
    /// Signed by the pinned key for this node: the [`signer_id`] of that key and node.
    Pinned(String),
    /// Not signed by the pinned key, or signed for another node: refused.
    Refused,
}

/// The id of One's command key `key` (raw Ed25519) as pinned by the node `server`: what a
/// command verified under it was signed by. It names the key by a digest and never holds a
/// secret; another key or another node is another id.
#[must_use]
pub fn signer_id(key: &[u8], server: &str) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(&ring::digest::SHA256, key);
    let mut id = format!("{server}/ed25519:");
    for byte in digest.as_ref().iter().take(16) {
        // Writing to a String cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    id
}

#[derive(Default)]
struct Held {
    /// The node key (PKCS#8 DER).
    key: Option<Vec<u8>>,
    /// The certificate One issued for it (PEM).
    cert: Option<String>,
    /// The server the certificate names.
    server: Option<String>,
    /// When the certificate is renewed (unix seconds).
    renew_at: Option<u64>,
    /// One's command key (raw Ed25519): commands must be signed by it.
    one_key: Option<Vec<u8>>,
    /// The installation's release key (raw Ed25519): agent updates must be signed by it.
    release_key: Option<Vec<u8>>,
}

/// The node's identity, shared by the link (the `hello` proof, the command checks) and the
/// renewal.
#[derive(Clone, Default)]
pub struct Identity {
    dir: Option<PathBuf>,
    held: Arc<RwLock<Held>>,
    /// Wakes the renewal when One refused the certificate at a handshake.
    wanted: Arc<tokio::sync::Notify>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("Identity")
            .field("server", &held.server)
            .field("has_key", &held.key.is_some())
            .field("has_certificate", &held.cert.is_some())
            .field("pinned", &held.one_key.is_some())
            .finish_non_exhaustive()
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

impl Identity {
    /// The identity kept under `state_dir` (or in memory only).
    #[must_use]
    pub fn load(state_dir: Option<&Path>) -> Self {
        let dir = state_dir.map(|d| d.join("identity"));
        let mut held = Held::default();
        if let Some(dir) = &dir {
            held.key = std::fs::read(dir.join("node.key")).ok();
            held.cert = std::fs::read_to_string(dir.join("node.crt")).ok();
            held.server = std::fs::read_to_string(dir.join("server"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            held.one_key = std::fs::read(dir.join("one.key"))
                .ok()
                .filter(|k| k.len() == 32);
            held.renew_at = std::fs::read_to_string(dir.join("renew_at"))
                .ok()
                .and_then(|t| t.trim().parse().ok());
            held.release_key = std::fs::read(dir.join("release.key"))
                .ok()
                .filter(|k| k.len() == 32);
        }
        Self {
            dir,
            held: Arc::new(RwLock::new(held)),
            wanted: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// One refused the certificate at a handshake (`bye identity`: it expired, or another
    /// enrollment with this server's token superseded it): ask for a new one now.
    pub fn refused(&self) {
        self.held
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .renew_at = Some(0);
        self.wanted.notify_one();
    }

    /// Resolves when [`Identity::refused`] asked for a new certificate.
    pub async fn wanted(&self) {
        self.wanted.notified().await;
    }

    fn keep(&self, name: &str, bytes: &[u8]) {
        if let Some(dir) = &self.dir
            && let Err(e) = write_private(&dir.join(name), bytes)
        {
            tracing::error!(file = name, error = %e, "identity: could not keep a file");
        }
    }

    /// The node key, made on first use.
    fn key(&self) -> Result<Vec<u8>, String> {
        if let Some(key) = self
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .key
            .clone()
        {
            return Ok(key);
        }
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|_| "the node key could not be generated".to_owned())?
            .as_ref()
            .to_vec();
        self.keep("node.key", &pkcs8);
        self.held
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .key = Some(pkcs8.clone());
        Ok(pkcs8)
    }

    /// A certificate signing request for the node key (PEM).
    ///
    /// # Errors
    /// When the key cannot be made or encoded.
    pub fn csr(&self) -> Result<String, String> {
        let der = self.key()?;
        let key = rcgen::KeyPair::try_from(der.as_slice()).map_err(|e| e.to_string())?;
        let mut params = rcgen::CertificateParams::default();
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "ever-node");
        params.distinguished_name = dn;
        params
            .serialize_request(&key)
            .and_then(|r| r.pem())
            .map_err(|e| e.to_string())
    }

    /// Takes the answer of the certificate route.
    ///
    /// # Errors
    /// When the answer is not one.
    pub fn accept(&self, answer: &Value) -> Result<(), String> {
        let text = |k: &str| {
            answer
                .get(k)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("the certificate answer has no `{k}`"))
        };
        let cert = text("certificate")?;
        let server = text("server")?;
        let one_key = STANDARD
            .decode(text("command_key")?)
            .ok()
            .filter(|k| k.len() == 32)
            .ok_or_else(|| "the command key is not an Ed25519 key".to_owned())?;
        let renew_at = answer
            .get("renew_at")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| now_secs() + 86_400);
        {
            let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
            // Pinned once: a later answer naming another key is refused (decision 8a: one
            // installation controls a host; moving it is `agent.reenroll`, spec H37).
            if let Some(pinned) = &held.one_key
                && *pinned != one_key
            {
                return Err(
                    "the answer names another Ever One than the one this node pinned".into(),
                );
            }
        }
        self.keep("node.crt", cert.as_bytes());
        self.keep("server", server.as_bytes());
        self.keep("one.key", &one_key);
        self.keep("renew_at", renew_at.to_string().as_bytes());
        // The release key is pinned once, like the command key (decision 15).
        let release_key = answer
            .get("release_key")
            .and_then(Value::as_str)
            .and_then(|k| STANDARD.decode(k).ok())
            .filter(|k| k.len() == 32);
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = release_key {
            match &held.release_key {
                None => {
                    self.keep("release.key", &key);
                    held.release_key = Some(key);
                }
                Some(pinned) if *pinned != key => {
                    tracing::warn!(
                        "identity: the answer names another release key; the pinned one stays"
                    );
                }
                Some(_) => {}
            }
        }
        held.cert = Some(cert);
        held.server = Some(server);
        held.one_key = Some(one_key);
        held.renew_at = Some(renew_at);
        Ok(())
    }

    /// Whether the node has no certificate or its renewal is due.
    #[must_use]
    pub fn needs_certificate(&self) -> bool {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        held.cert.is_none() || held.renew_at.is_none_or(|at| now_secs() >= at)
    }

    /// When the next renewal is due, from now.
    #[must_use]
    pub fn renew_in(&self) -> Duration {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        Duration::from_secs(held.renew_at.map_or(0, |at| at.saturating_sub(now_secs())))
    }

    /// The certificate and a proof of its key for `hello`, when the node has a certificate.
    #[must_use]
    pub fn hello_proof(&self, boot: &str, at_ms: u64) -> Option<(String, String)> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let (cert, server, key) = (
            held.cert.as_ref()?,
            held.server.as_ref()?,
            held.key.as_ref()?,
        );
        let rng = ring::rand::SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key, &rng).ok()?;
        let signature = pair.sign(&rng, &hello_message(server, boot, at_ms)).ok()?;
        Some((cert.clone(), STANDARD.encode(signature.as_ref())))
    }

    /// The release key pinned at enrolment, when One has one.
    #[must_use]
    pub fn release_key(&self) -> Option<Vec<u8>> {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .release_key
            .clone()
    }

    /// Whether One's command key is pinned.
    #[must_use]
    pub fn pinned(&self) -> bool {
        self.held
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .one_key
            .is_some()
    }

    /// Whether `command` carries a valid signature by the pinned key. Without a pinned key every
    /// command passes (an agent that has not enrolled for a certificate yet).
    #[must_use]
    pub fn verify(&self, command: &Command) -> bool {
        self.signer(command) != Signer::Refused
    }

    /// How `command` stands against the pinned key (decision 14): signed by it for this node
    /// (with the [`signer_id`] of that key and node), refused, or passed because nothing is
    /// pinned yet (an agent that has not enrolled for a certificate).
    #[must_use]
    pub fn signer(&self, command: &Command) -> Signer {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let (Some(key), Some(server)) = (held.one_key.as_ref(), held.server.as_ref()) else {
            return if held.one_key.is_none() {
                Signer::Unpinned
            } else {
                Signer::Refused
            };
        };
        let Some(sig) = command.sig.as_deref().and_then(|s| STANDARD.decode(s).ok()) else {
            return Signer::Refused;
        };
        if ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(&command_message(server, command), &sig)
            .is_ok()
        {
            Signer::Pinned(signer_id(key, server))
        } else {
            Signer::Refused
        }
    }

    /// Asks One for a certificate (a first one or a renewal) with the server token.
    ///
    /// # Errors
    /// When One cannot be reached or refuses (a revoked node, decision 8a).
    pub async fn enroll(
        &self,
        http: &reqwest::Client,
        url: &str,
        token: &str,
    ) -> Result<(), String> {
        let csr = self.csr()?;
        let answer = http
            .post(format!(
                "{}/v1/compute/agent/certificate",
                url.trim_end_matches('/')
            ))
            .bearer_auth(token)
            .json(&json!({ "csr": csr }))
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !answer.status().is_success() {
            return Err(format!("the platform answered {}", answer.status()));
        }
        let body: Value = answer
            .json()
            .await
            .map_err(|e| e.without_url().to_string())?;
        self.accept(&body)
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ever_one_node_proto::command::Command;
    use ever_one_node_proto::identity::command_message;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use serde_json::json;

    use super::{Identity, Signer, signer_id};

    fn one() -> Ed25519KeyPair {
        let rng = ring::rand::SystemRandom::new();
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap()
    }

    fn command(sig: Option<String>) -> Command {
        Command {
            id: "cmd_1".into(),
            key: "k1".into(),
            name: "facts".into(),
            payload: json!({ "a": 1 }),
            expires_at_ms: Some(10),
            principal: Some("acc_1".into()),
            plan: None,
            sig,
        }
    }

    fn signed(by: &Ed25519KeyPair, server: &str, mut c: Command) -> Command {
        c.sig = Some(STANDARD.encode(by.sign(&command_message(server, &c)).as_ref()));
        c
    }

    #[test]
    fn commands_must_be_signed_by_the_pinned_one() {
        // A-H04-8: once pinned, only One's own signature runs a command.
        let id = Identity::load(None);
        assert!(
            id.verify(&command(None)),
            "nothing pinned yet: an unenrolled agent"
        );
        assert_eq!(id.signer(&command(None)), Signer::Unpinned);
        let real = one();
        let forged = one();
        id.accept(&json!({
            "certificate": "-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n",
            "server": "srv_1",
            "command_key": STANDARD.encode(real.public_key().as_ref()),
            "renew_at": u64::MAX,
        }))
        .unwrap();
        assert!(id.pinned());
        assert!(
            id.verify(&signed(&real, "srv_1", command(None))),
            "One's signature"
        );
        // Spec 080 decision 23: what a command was verified under names the key and the node.
        let under = signer_id(real.public_key().as_ref(), "srv_1");
        assert_eq!(
            id.signer(&signed(&real, "srv_1", command(None))),
            Signer::Pinned(under.clone())
        );
        assert_ne!(under, signer_id(forged.public_key().as_ref(), "srv_1"));
        assert_ne!(under, signer_id(real.public_key().as_ref(), "srv_2"));
        assert!(under.starts_with("srv_1/ed25519:") && under.len() == "srv_1/ed25519:".len() + 32);
        assert_eq!(id.signer(&command(None)), Signer::Refused);
        assert!(!id.verify(&command(None)), "unsigned");
        assert!(
            !id.verify(&signed(&forged, "srv_1", command(None))),
            "another key"
        );
        assert!(
            !id.verify(&signed(&real, "srv_2", command(None))),
            "signed for another node"
        );
        let mut tampered = signed(&real, "srv_1", command(None));
        tampered.payload = json!({ "a": 2 });
        assert!(!id.verify(&tampered), "changed after signing");
        // Another installation's answer cannot replace the pinned key.
        assert!(
            id.accept(&json!({
                "certificate": "c", "server": "srv_1",
                "command_key": STANDARD.encode(forged.public_key().as_ref()),
            }))
            .is_err()
        );
    }

    #[test]
    fn the_key_and_the_certificate_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("ever-one-identity-{}", ulid::Ulid::new()));
        let first = Identity::load(Some(&dir));
        let csr = first.csr().unwrap();
        assert!(csr.starts_with("-----BEGIN CERTIFICATE REQUEST-----"));
        assert!(first.needs_certificate());
        let real = one();
        first
            .accept(&json!({
                "certificate": "-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n",
                "server": "srv_9",
                "command_key": STANDARD.encode(real.public_key().as_ref()),
                "renew_at": u64::MAX,
            }))
            .unwrap();
        let again = Identity::load(Some(&dir));
        assert!(again.pinned() && !again.needs_certificate());
        // The same key: a CSR made after the restart carries the same public key.
        let parsed = |pem: &str| {
            use rcgen::PublicKeyData as _;
            rcgen::CertificateSigningRequestParams::from_pem(pem)
                .unwrap()
                .public_key
                .der_bytes()
                .to_vec()
        };
        assert_eq!(parsed(&csr), parsed(&again.csr().unwrap()));
        let (_, proof) = again.hello_proof("boot-1", 1).unwrap();
        assert!(!proof.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
