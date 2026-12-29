//! A gateway's policy document (S2 section 5), made from One's tables and signed (T16, part 2).
//!
//! One writes the contract's [`Policy`]; the gateway reads it with the shared crate
//! `ever-app-policy`, so it goes through that crate's own writer: the document as sorted JSON in
//! parts of at most 1 MiB and the head that names them, whose exact bytes the workspace's policy
//! key signs. The same tables at the same time give the same bytes: the apps are sorted, and
//! nothing else in the document has an order of its own.
//!
//! What is not in a document yet: people, groups and grants (their tables come with their tasks),
//! and the services' limits, which the gateway does not read before T40 (a block it does not know
//! is refused). A withdrawn app is left out; its host is kept by its row.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_app_policy::{PolicyDocument, PolicyPart, write_policy};
use ever_one_app_gateway_api::policy::{AppEntry, PROTOCOL, Policy, SignInRules};
use ever_one_core::OneError;
use ever_one_crypto::es256::Es256Signer;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

/// How long until the console warns that a gateway's document is old.
pub const STALE_AFTER: &str = "PT24H";

/// How long until a gateway offers nothing that needs One any more.
pub const REFUSE_AFTER: &str = "P30D";

/// What a document is made of, besides its apps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header<'a> {
    /// The gateway (`gtw_…`).
    pub gateway: &'a str,
    /// Its workspace.
    pub workspace: &'a str,
    /// The control plane that writes the gateway's documents (`cp_…`), as the gateway pinned it.
    pub owner: &'a str,
    /// This document's version: above every one before.
    pub version: u64,
    /// When One wrote it.
    pub issued_at: OffsetDateTime,
}

/// An app's row as the document takes it: the contract's shapes, as the table keeps them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRow {
    /// The app (`app_…`).
    pub app: String,
    /// Its environment.
    pub environment: String,
    /// Its exact host.
    pub host: String,
    /// `AppUpstream`.
    pub route: Value,
    /// `Access`.
    pub access: Value,
    /// `AppSignIn`.
    pub sign_in: Value,
    /// Paths only the gateway calls.
    pub closed_paths: Value,
    /// Paths a test call may ask.
    pub check_paths: Value,
    /// What One last told the gateway (`AppState`), if anything.
    pub told: Option<String>,
}

impl AppRow {
    /// The app as the document writes it.
    ///
    /// # Errors
    /// A column that does not hold the contract's shape.
    pub fn entry(&self) -> Result<AppEntry, OneError> {
        let wrong = |what: &str| {
            OneError::internal(format!(
                "app-gateway: the {what} of the app {} in {} is not the contract's",
                self.app, self.environment
            ))
        };
        let mut entry = Map::new();
        entry.insert("id".into(), json!(self.app));
        entry.insert("environment".into(), json!(self.environment));
        entry.insert("host".into(), json!(self.host));
        entry.insert("route".into(), self.route.clone());
        entry.insert("access".into(), self.access.clone());
        entry.insert("signIn".into(), self.sign_in.clone());
        entry.insert("closedPaths".into(), self.closed_paths.clone());
        entry.insert("checkPaths".into(), self.check_paths.clone());
        if let Some(told) = &self.told {
            entry.insert("state".into(), json!(told));
        }
        let entry: AppEntry =
            serde_json::from_value(Value::Object(entry)).map_err(|_| wrong("row"))?;
        Ok(entry)
    }
}

/// The document of `header` with `apps`, sorted by app and environment.
#[must_use]
pub fn policy_of(header: &Header<'_>, mut apps: Vec<AppEntry>) -> Policy {
    apps.sort_by(|a, b| (&a.id, &a.environment).cmp(&(&b.id, &b.environment)));
    Policy {
        protocol: PROTOCOL,
        gateway: header.gateway.to_owned(),
        version: header.version,
        local_seen: None,
        issued_at: header.issued_at,
        stale_after: STALE_AFTER.to_owned(),
        refuse_after: REFUSE_AFTER.to_owned(),
        workspace: header.workspace.to_owned(),
        owner: header.owner.to_owned(),
        apps,
        people: Vec::new(),
        groups: Vec::new(),
        limits: Map::new(),
        sign_in: SignInRules::default(),
    }
}

/// A document written and signed: what is kept of each version, and what the gateway is offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    /// Its version.
    pub version: u64,
    /// The head's exact bytes.
    pub head: Vec<u8>,
    /// The policy key's signature over them (ES256, `r || s`).
    pub signature: Vec<u8>,
    /// The parts, in the head's order.
    pub parts: Vec<PolicyPart>,
}

impl Signed {
    /// What the gateway is offered over the link: `{ head, signature }`, each in base64url.
    #[must_use]
    pub fn offer(&self) -> Value {
        offer(&self.head, &self.signature)
    }
}

/// The offer of a kept version: `{ head, signature }`, each in base64url.
#[must_use]
pub fn offer(head: &[u8], signature: &[u8]) -> Value {
    json!({
        "head": URL_SAFE_NO_PAD.encode(head),
        "signature": URL_SAFE_NO_PAD.encode(signature),
    })
}

/// Writes `policy` as the gateway reads it and signs its head with `signer`.
///
/// # Errors
/// A document the shared crate refuses to write (a shape the gateway would refuse), or a signature
/// that could not be made.
pub fn sign(policy: &Policy, signer: &Es256Signer) -> Result<Signed, OneError> {
    let value = serde_json::to_value(policy)
        .map_err(|e| OneError::internal(format!("app-gateway: a document: {e}")))?;
    let document: PolicyDocument = serde_json::from_value(value).map_err(|e| {
        OneError::internal(format!(
            "app-gateway: the document of {} is not the gateway's form: {e}",
            policy.gateway
        ))
    })?;
    let written = write_policy(&document, None, None).map_err(|refusal| {
        OneError::internal(format!(
            "app-gateway: the document of {} cannot be written: {refusal}",
            policy.gateway
        ))
    })?;
    let signature = signer
        .sign(&written.head)
        .map_err(|e| OneError::internal(format!("app-gateway: a signature: {e}")))?;
    Ok(Signed {
        version: policy.version,
        head: written.head,
        signature: signature.to_vec(),
        parts: written.parts,
    })
}

#[cfg(test)]
mod tests {
    use ever_app_policy::{PolicyExpected, PolicyReason, SignedHead, read_policy};
    use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
    use serde_json::{Map, Value, json};
    use time::OffsetDateTime;

    use super::{AppRow, Header, Signed, policy_of, sign};

    const AT: i64 = 1_797_811_200;

    fn row(app: &str, environment: &str, port: u16) -> AppRow {
        AppRow {
            app: app.to_owned(),
            environment: environment.to_owned(),
            host: format!("{app}-{environment}.apps.example.com").replace('_', "-"),
            route: json!({ "port": port }),
            access: json!({ "default": "invited", "roles": ["editor"] }),
            sign_in: json!({ "mode": "headers", "headers": { "user": "X-User" } }),
            closed_paths: json!(["/events"]),
            check_paths: json!([]),
            told: Some("ready".to_owned()),
        }
    }

    fn header(version: u64) -> Header<'static> {
        Header {
            gateway: "gtw_1",
            workspace: "wks_1",
            owner: "cp_1",
            version,
            issued_at: OffsetDateTime::from_unix_timestamp(AT).unwrap(),
        }
    }

    fn signed(signer: &Es256Signer, version: u64, rows: &[AppRow]) -> Signed {
        let apps = rows.iter().map(|row| row.entry().unwrap()).collect();
        sign(&policy_of(&header(version), apps), signer).unwrap()
    }

    fn jwk(signer: &Es256Signer) -> Map<String, Value> {
        let kid = signer.public().thumbprint();
        let Value::Object(jwk) = signer.public().jwk(&kid) else {
            panic!("a JWK is an object")
        };
        jwk
    }

    /// What the gateway does with an offer: it reads the head, fetches the parts it names and
    /// reads the whole, with the key and owner it pinned (`ever-app-policy`, as the core calls it).
    fn read(
        signed: &Signed,
        key: &Map<String, Value>,
        owner: &str,
        newer_than: u64,
    ) -> Result<ever_app_policy::PolicyRead, PolicyReason> {
        let head = SignedHead {
            head: &signed.head,
            signature: &signed.signature,
            next_signature: None,
        };
        let expected = PolicyExpected {
            gateway: "gtw_1",
            workspace: "wks_1",
            owner,
            key,
            newer_than,
        };
        let part = |digest: &str| {
            let part = signed.parts.iter().find(|part| part.digest == digest);
            part.map(|part| part.bytes.clone())
        };
        let verify = |key: &Map<String, Value>, signature: &[u8], text: &[u8]| {
            Es256PublicKey::from_jwk(&Value::Object(key.clone()))
                .is_some_and(|key| key.verifies(text, signature))
        };
        read_policy(head, part, expected, verify, None).map_err(|refusal| refusal.reason)
    }

    /// The same tables at the same time give the same bytes, in whatever order the rows come.
    #[test]
    fn the_same_tables_give_the_same_bytes() {
        let (_, signer) = Es256Signer::generate().unwrap();
        let rows = [
            row("app_b", "prod", 3000),
            row("app_a", "staging", 3001),
            row("app_a", "prod", 3002),
        ];
        let one = signed(&signer, 7, &rows);
        let mut turned = rows.clone();
        turned.reverse();
        let two = signed(&signer, 7, &turned);
        assert_eq!(one.head, two.head);
        assert_eq!(one.parts, two.parts);
        // ES256 signatures differ each time; each is good for the same head.
        let key = jwk(&signer);
        assert!(read(&one, &key, "cp_1", 0).is_ok());
        assert!(read(&two, &key, "cp_1", 0).is_ok());
        let offer = one.offer();
        assert_eq!(offer.as_object().map(Map::len), Some(2), "{offer}");
    }

    /// The gateway's own reader takes One's document whole: the apps sorted, as One wrote them.
    #[test]
    fn the_gateways_reader_takes_ones_document() {
        let (_, signer) = Es256Signer::generate().unwrap();
        let rows = [row("app_b", "prod", 3000), row("app_a", "prod", 3001)];
        let read = read(&signed(&signer, 1, &rows), &jwk(&signer), "cp_1", 0).unwrap();
        assert_eq!(read.head.version, 1);
        assert_eq!(read.head.gateway, "gtw_1");
        let document = read.policy.document();
        let apps: Vec<_> = document.apps.iter().map(|app| app.id.as_str()).collect();
        assert_eq!(apps, ["app_a", "app_b"]);
        assert_eq!(document.owner, "cp_1");
        assert_eq!(document.workspace, "wks_1");
        assert!(read.policy.app_at("app-b-prod.apps.example.com").is_some());
    }

    /// A-H67-30, One's side: an older version, another key or another owner is refused.
    #[test]
    fn an_older_version_another_key_or_another_owner_is_refused() {
        let (_, signer) = Es256Signer::generate().unwrap();
        let (_, other) = Es256Signer::generate().unwrap();
        let document = signed(&signer, 5, &[row("app_a", "prod", 3000)]);
        let key = jwk(&signer);
        assert!(read(&document, &key, "cp_1", 4).is_ok());
        assert_eq!(
            read(&document, &key, "cp_1", 5).err(),
            Some(PolicyReason::Version)
        );
        assert_eq!(
            read(&document, &jwk(&other), "cp_1", 0).err(),
            Some(PolicyReason::Signature)
        );
        assert_eq!(
            read(&document, &key, "cp_2", 0).err(),
            Some(PolicyReason::Owner)
        );
    }

    /// A row that does not hold the contract's shape is no document.
    #[test]
    fn a_row_that_is_not_the_contracts_is_refused() {
        let mut wrong = row("app_a", "prod", 3000);
        wrong.access = json!({ "default": "anyone" });
        assert!(wrong.entry().is_err());
        let mut unknown = row("app_a", "prod", 3000);
        unknown.sign_in = json!({ "mode": "headers", "secret": "x" });
        assert!(unknown.entry().is_err());
    }
}
