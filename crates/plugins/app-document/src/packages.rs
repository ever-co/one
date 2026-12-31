//! Read-only verification of a compact, signed distribution. An attachment
//! never selects the verification key, grants authority or causes a checkout.
use crate::{Deps, READ, feature_off, signers::Registry};
use async_trait::async_trait;
use ever_one_app_release::{INLINE_LIMIT, Source, checked_identity};
use ever_one_core::OneError;
use ever_one_deploy_api::pipeline::AppSigner;
use ever_one_plugin_api::{Action, ActionContext, actions::required_str};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

pub(super) struct Verify(pub(super) Deps);
// Do not queue an unbounded number of signed archives on blocking workers.
static CHECKS: Semaphore = Semaphore::const_new(4);

fn invalid() -> OneError {
    OneError::invalid("the signed release does not match the selected source, publisher or digests")
}

#[async_trait]
impl Action for Verify {
    fn name(&self) -> &'static str {
        "app-document.packages.verify"
    }
    fn description(&self) -> &'static str {
        "Check a signed public App attachment and its expected identity against this workspace's current publisher policy. No install or grant."
    }
    fn permission(&self) -> &'static str {
        READ
    }
    fn input_schema(&self) -> Value {
        let digest = json!({"type":"string","minLength":71,"maxLength":71});
        json!({"type":"object","properties":{
            "workspace_id":{"type":"string"},
            "repository":{"type":"string","maxLength":512},
            "tag":{"type":"string","maxLength":128},
            "publisher":digest,"attachment":digest,"package":digest,
            "release":{"type":"string","minLength":1,"maxLength":INLINE_LIMIT}
        },"required":["workspace_id","repository","tag","publisher","attachment","package","release"],
           "additionalProperties":false})
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        if !self.0.on {
            return Err(feature_off());
        }
        let workspace = cx.workspace;
        if input["workspace_id"] != workspace.to_string() {
            return Err(OneError::forbidden("the selected App workspace changed"));
        }
        if input["release"]
            .as_str()
            .is_none_or(|s| s.is_empty() || s.len() > INLINE_LIMIT)
        {
            return Err(invalid());
        }
        let source = Source::parse(required_str(&input, "repository")?).map_err(|_| invalid())?;
        let publisher = required_str(&input, "publisher")?.to_owned();
        let issuers = Registry(self.0.pool.clone());
        let key = issuers.approved(workspace, &publisher).await?;
        let slot = CHECKS
            .try_acquire()
            .map_err(|_| OneError::conflict("App package checks are busy. Try again."))?;
        let checked = tokio::task::spawn_blocking(move || {
            let _slot = slot;
            // Keep every byte including trailing whitespace for the attachment pin.
            let bytes = input["release"].as_str().ok_or_else(invalid)?.as_bytes();
            let identity = checked_identity(&source, required_str(&input, "tag")?, bytes, &key)
                .map_err(|_| invalid())?;
            for field in ["repository", "publisher", "tag", "package", "attachment"] {
                if input[field] != identity[field] {
                    return Err(invalid());
                }
            }
            Ok(identity)
        })
        .await
        .map_err(|_| invalid())??;
        // A withdrawal or expiry while opening the archive invalidates this result.
        issuers.approved(workspace, &publisher).await?;
        Ok(json!({"workspace":workspace.to_string(),"status":"verified","identity":checked}))
    }
}
