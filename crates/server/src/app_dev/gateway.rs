//! Single-process local profile. The production gateway checks the signed policy and every request.
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use ever_one_app_gateway_core::{
    Bytes, Decision, Entry, Event, Offer, Part, Pin, Profile, Reach, Settings,
};
use ever_one_app_gateway_server::{
    serve::{Apps, Limits, LocalSite, Running, Serve, system_clock},
    shell::{Outside, Shell},
    store::Store,
    vault::Vault,
};
use ever_one_crypto::es256::Es256Signer;
use serde_json::{Map, json};
use sha2::{Digest as _, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::net::TcpListener;

const GATEWAY: &str = "gtw_local";
const OWNER: &str = "cp_local";
const WORKSPACE: &str = "wks_local";

struct Document(Part);

impl Outside for Document {
    fn body(&mut self, _: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready(None)
    }

    fn parts(&mut self, digests: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        std::future::ready(if digests == std::slice::from_ref(&self.0.digest) {
            vec![self.0.clone()]
        } else {
            vec![]
        })
    }
}

fn settings(signer: &Es256Signer, port: u16) -> Settings {
    let jwk = signer.public().jwk("");
    let mut key = Map::new();
    for field in ["kty", "crv", "x", "y"] {
        key.insert(field.to_owned(), jwk[field].clone());
    }
    Settings {
        gateway: GATEWAY.to_owned(),
        workspace: WORKSPACE.to_owned(),
        pin: Pin {
            key,
            owner: OWNER.to_owned(),
        },
        home: "apps.localhost".to_owned(),
        profile: Profile::Local { port },
        entry: Entry::default(),
        reach: Reach::Machine,
    }
}

fn offer(
    signer: &Es256Signer,
    host: &str,
    app: &str,
    port: u16,
    preview: Option<&super::roster::Roster>,
) -> Result<(Offer, Document)> {
    let now = OffsetDateTime::now_utc()
        .replace_nanosecond(0)?
        .format(&Rfc3339)?;
    let mut policy = json!({
        "protocol": 1, "gateway": GATEWAY, "version": 1, "issuedAt": now,
        "staleAfter": "P7D", "refuseAfter": "P30D", "workspace": WORKSPACE, "owner": OWNER,
        "apps": [{
            "id": app, "environment": "development", "host": host,
            "route": { "port": port },
            "access": { "default": "public", "publicRoutes": [], "roles": ["admin", "user"] },
            "grants": [],
        }],
        "people": [], "groups": [],
    });
    if let Some(roster) = preview {
        policy["apps"][0]["environment"] = json!("local");
        policy["people"] = roster.policy["people"].clone();
        policy["groups"] = roster.policy["groups"].clone();
        policy["apps"][0]["access"]["roles"] = roster.policy["roles"].clone();
        policy["apps"][0]["grants"] = roster.policy["grants"].clone();
    }
    let policy = serde_json::to_vec(&policy)?;
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&policy)));
    let head = serde_json::to_vec(&json!({
        "gateway": GATEWAY, "kind": "policy", "parts": [digest],
        "protocol": 1, "size": policy.len(), "version": 1,
    }))?;
    let policy_offer = Offer {
        signature: Bytes(signer.sign(&head)?.to_vec()),
        head: Bytes(head),
        next_signature: None,
    };
    Ok((
        policy_offer,
        Document(Part {
            digest,
            bytes: Bytes(policy),
        }),
    ))
}

type Preview<'a> = (
    &'a super::roster::Roster,
    tokio::sync::watch::Receiver<ever_one_app_gateway_core::PreviewPerson>,
);

async fn prepare(
    listener: &TcpListener,
    host: &str,
    app: &str,
    port: u16,
    apps: Apps,
    owner: Option<&super::owner::Owner>,
    selection: Option<Preview<'_>>,
) -> Result<Serve> {
    let signer = Es256Signer::generate()?.1;
    let settings = settings(&signer, listener.local_addr()?.port());
    let issuer = match (owner, selection.is_some()) {
        (Some(owner), true) => owner.issuer().await?,
        _ => None,
    };
    let (vault, keys) = match issuer {
        Some((vault, store)) => (vault, Some(store)),
        None => (Vault::read(GATEWAY, &Vault::new_line("k1")?)?, None),
    };
    let (policy_offer, mut doc) = offer(
        &signer,
        host,
        app,
        port,
        selection.as_ref().map(|(r, _)| *r),
    )?;
    let shell = match selection {
        None => Shell::new(settings, Store::ephemeral().await?, vault),
        Some((_, selection)) => Shell::preview(settings, vault, selection).await?,
    };
    let shell = match owner {
        Some(owner) => owner.configure(shell),
        None => shell,
    };
    let shell = Arc::new(match keys {
        Some(store) => shell.with_preview_issuer(store).await?,
        None => shell,
    });
    let clock = system_clock();
    match shell
        .event(Event::Policy(policy_offer), clock(), &mut doc)
        .await?
    {
        Decision::PolicyTaken {
            version: 1,
            held,
            waiting: 0,
            changes_unknown: false,
        } if held.is_empty() => {}
        Decision::PolicyRefused { reason, path } => {
            bail!("local gateway refused its policy ({reason}, {path:?})")
        }
        _ => bail!("local gateway could not accept this policy"),
    }
    Ok(Serve {
        shell,
        clock,
        limits: Limits::default(),
        apps,
        copies: None,
    })
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) struct LocalKeys {
    pub(super) public: String,
    pub(super) origin: String,
    pub(super) environment: &'static str,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) async fn worker(
    listener: &TcpListener,
    host: &str,
    path: std::path::PathBuf,
    owner: Option<&super::owner::Owner>,
    selection: Option<Preview<'_>>,
) -> Result<(Serve, LocalKeys)> {
    use ever_one_app_gateway_core::{Head, Peer};
    use ever_one_app_gateway_server::{serve::KEY_SET_PATH, shell::Nothing};

    let environment = if selection.is_some() {
        "local"
    } else {
        "development"
    };
    let port = listener.local_addr()?.port();
    let serve = prepare(
        listener,
        host,
        "app_local",
        port,
        Apps::Inner(path),
        owner,
        selection,
    )
    .await?;
    // The policy and sessions are fresh for each run. Obtain only the public key set,
    // from the same gateway event that answers the well-known URL. No external fetch.
    let shell = &serve.shell;
    let now = (serve.clock)();
    shell.event(Event::Timer, now, &mut Nothing).await?;
    let home = format!("apps.localhost:{port}");
    let head = Head {
        method: "GET".into(),
        host: home.clone(),
        path: KEY_SET_PATH.into(),
        query: None,
        fields: vec![],
        peer: Peer::Address("127.0.0.1".into()),
    };
    let Decision::Answer(reply) = shell.event(Event::Request(head), now, &mut Nothing).await?
    else {
        bail!("missing local issuer")
    };
    let document: serde_json::Value = serde_json::from_str(&reply.body)?;
    anyhow::ensure!(
        reply.status == 200
            && document["keys"]
                .as_array()
                .is_some_and(|keys| !keys.is_empty()
                    && keys.iter().all(|key| key.get("d").is_none()
                        && key["use"] == "sig"
                        && key["alg"] == "ES256")),
        "missing gateway public keys"
    );
    let keys = LocalKeys {
        public: reply.body,
        origin: format!("http://{home}"),
        environment,
    };
    Ok((serve, keys))
}

pub(super) async fn start(
    listener: TcpListener,
    host: &str,
    site: LocalSite,
    owner: Option<&super::owner::Owner>,
) -> Result<Running> {
    let serve = prepare(
        &listener,
        host,
        &site.app,
        site.port,
        Apps::Host("127.0.0.1".to_owned()),
        owner,
        None,
    )
    .await?;
    Ok(tokio::time::timeout(Duration::from_secs(10), serve.start_local(listener, site)).await??)
}
