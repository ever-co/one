//! H68 §5 workspace actions. The action registry checks the permission.
//! Mutations also require a signed-in human browser session.
use super::{Signer, change, list};
use crate::{Deps, READ, SIGN_TRUST, feature_off};
use async_trait::async_trait;
use ever_one_app_release::publisher_digest;
use ever_one_core::OneError;
use ever_one_plugin_api::{Action, ActionContext, actions::required_str};
use serde_json::{Value, json};
use std::sync::Arc;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

enum Operation {
    List,
    Add,
    Withdraw,
}
struct Manage(Deps, Operation);

pub(crate) fn register(deps: &Deps) -> Vec<Arc<dyn Action>> {
    [Operation::List, Operation::Add, Operation::Withdraw]
        .into_iter()
        .map(|op| Arc::new(Manage(deps.clone(), op)) as Arc<dyn Action>)
        .collect()
}

fn fingerprint(input: &str) -> Result<String, OneError> {
    let hex = input.strip_prefix("sha256:").unwrap_or(input);
    if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(OneError::invalid(
            "expected a full SHA-256 publisher fingerprint",
        ));
    }
    Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
}

fn instant(input: &str) -> Result<OffsetDateTime, OneError> {
    OffsetDateTime::parse(input, &Rfc3339)
        .ok()
        .filter(|t| t.year() > 0 && t.nanosecond().is_multiple_of(1000))
        .ok_or_else(|| {
            OneError::invalid("use an RFC 3339 timestamp with at most microsecond precision")
        })
}

fn registration<'a>(input: &'a Value, digest: &str) -> Result<Signer<'a>, OneError> {
    let name = required_str(input, "name")?;
    let pem = required_str(input, "public_key")?;
    let from = instant(required_str(input, "valid_from")?)?;
    let until = instant(required_str(input, "valid_until")?)?;
    if !(1..=100).contains(&name.len())
        || name.trim() != name
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
    {
        return Err(OneError::invalid(
            "use a short publisher name with letters, digits, spaces, dots, hyphens or underscores",
        ));
    }
    if until <= from {
        return Err(OneError::invalid("the signer validity window is empty"));
    }
    if pem.len() > 4096 || publisher_digest(pem).ok().as_deref() != Some(digest) {
        return Err(OneError::invalid(
            "the public key must match the independently supplied fingerprint",
        ));
    }
    Ok(Signer {
        name,
        jwk: ever_one_crypto::ecdsa::public_jwk(pem)
            .ok_or_else(|| OneError::invalid("expected a P-256 publisher key"))?,
        from,
        until,
    })
}

#[async_trait]
impl Action for Manage {
    fn name(&self) -> &'static str {
        match self.1 {
            Operation::List => "app-document.signers.list",
            Operation::Add => "app-document.signers.add",
            Operation::Withdraw => "app-document.signers.withdraw",
        }
    }
    fn description(&self) -> &'static str {
        match self.1 {
            Operation::List => {
                "List workspace App publishers, fingerprints, validity windows and withdrawal status."
            }
            Operation::Add => {
                "Approve a named App publisher for a fixed time in this workspace from a browser session."
            }
            Operation::Withdraw => {
                "Withdraw the App publisher from this workspace for new private releases. Running Apps continue."
            }
        }
    }
    fn input_schema(&self) -> Value {
        let digest = json!({"type":"string","minLength":64,"maxLength":71});
        match self.1 {
            Operation::List => {
                json!({"type":"object","properties":{"after":digest},"additionalProperties":false})
            }
            Operation::Add => json!({"type":"object","additionalProperties":false,
                "properties":{"workspace_id":{"type":"string"},"name":{"type":"string","minLength":1,"maxLength":100},
                    "public_key":{"type":"string","minLength":1,"maxLength":4096},
                    "fingerprint":digest,"valid_from":{"type":"string","maxLength":40},"valid_until":{"type":"string","maxLength":40}},
                "required":["workspace_id","name","fingerprint","public_key","valid_from","valid_until"]}),
            Operation::Withdraw => {
                json!({"type":"object","properties":{"workspace_id":{"type":"string"},"fingerprint":digest},"required":["workspace_id","fingerprint"],"additionalProperties":false})
            }
        }
    }
    fn permission(&self) -> &'static str {
        if matches!(self.1, Operation::List) {
            READ
        } else {
            SIGN_TRUST
        }
    }
    fn destructive(&self) -> bool {
        matches!(self.1, Operation::Withdraw)
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        if !self.0.on {
            return Err(feature_off());
        }
        if matches!(self.1, Operation::List) {
            let after = input
                .get("after")
                .and_then(Value::as_str)
                .map(fingerprint)
                .transpose()?
                .unwrap_or_default();
            return list(&self.0.pool, cx.workspace, &after).await;
        }
        let denied = || {
            OneError::forbidden(
                "a workspace administrator signed in through a browser must decide publisher trust",
            )
        };
        if !cx.principal.is_browser()
            || required_str(&input, "workspace_id")? != cx.workspace.to_string()
        {
            return Err(denied());
        }
        let actor = cx.principal.account().ok_or_else(denied)?.to_string();
        let digest = fingerprint(required_str(&input, "fingerprint")?)?;
        let add = matches!(self.1, Operation::Add)
            .then(|| registration(&input, &digest))
            .transpose()?;
        change(&self.0.pool, cx.workspace, actor, &digest, add.as_ref()).await
    }
}
