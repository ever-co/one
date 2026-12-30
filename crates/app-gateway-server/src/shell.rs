//! The loop around the core (decision 5): it carries an event to the core and answers what the core needs,
//! from the store, the vault and the caller, until the core has decided. It reads nothing of a request
//! itself, and decides nothing.

use std::sync::{Mutex, MutexGuard, PoisonError};

use ever_one_app_gateway_core::{
    AnswerRules, Answered, AuditLine, Core, Decision, Event, Fields, KeyTable, Millis, Need, Part,
    Refusals, Reply, Settings, Step, StoreOp, Trouble,
};
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use ring::rand::{SecureRandom as _, SystemRandom};
use serde_json::{Map, Value};

use crate::link::{ControlKey, LinkError};
use crate::store::{Store, StoreError};
use crate::vault::Vault;

/// The core runs a rule again at most 8 times. After this many rounds every need is answered
/// [`Answered::Away`], which never opens a door.
const ROUNDS: u8 = 9;
/// After these the event ends without a decision.
const MOST_ROUNDS: u8 = 2 * ROUNDS;

/// What only the caller has.
pub trait Outside: Send {
    /// The body of the request, at most `limit` bytes; `None` when it is longer.
    fn body(&mut self, limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send;
    /// The parts of an offered document that can be had, by their digests.
    fn parts(&mut self, digests: &[String]) -> impl Future<Output = Vec<Part>> + Send;
}

/// Nothing from outside: for the timer, and for a request without a body.
#[derive(Debug, Clone, Copy, Default)]
pub struct Nothing;

impl Outside for Nothing {
    fn body(&mut self, _limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready(Some(Vec::new()))
    }

    fn parts(&mut self, _digests: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        std::future::ready(Vec::new())
    }
}

/// Why an event ended without a decision. The program answers it as a store that is away.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShellError {
    /// No random numbers: no session value, code or id could be made.
    #[error("this computer gives no random numbers")]
    Random,
    /// The core kept asking.
    #[error("the core asked more than {MOST_ROUNDS} rounds")]
    Rounds,
}

#[cfg(target_os = "linux")]
pub mod recovery;

/// One copy of the program: its core, and what answers the core.
pub struct Shell {
    enrollment: std::sync::OnceLock<crate::store::Enrollment>,
    core: Mutex<Core>,
    proof: Option<LocalProof>,
    issuer: Option<Store>,
    preview: Option<tokio::sync::watch::Receiver<ever_one_app_gateway_core::PreviewPerson>>,
    store: Store,
    vault: Vault,
    /// The keys as the store had them when a signature last needed one.
    keys: tokio::sync::Mutex<KeyTable>,
    random: SystemRandom,
    /// The last decision about a policy document, as the report names it (S2 section 5, rule 7).
    last_policy: Mutex<Option<Value>>,
    /// Refresh the change sender on a committed write or a new signed marker.
    local_write: tokio::sync::Notify,
}

struct LocalProof {
    key: zeroize::Zeroizing<[u8; 32]>,
    ready: tokio::sync::watch::Receiver<bool>,
}

impl std::fmt::Debug for Shell {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Shell").finish_non_exhaustive()
    }
}

impl Shell {
    /// A copy of the program over this store, with these sealing keys.
    #[must_use]
    pub fn new(settings: Settings, store: Store, vault: Vault) -> Self {
        Self {
            enrollment: std::sync::OnceLock::new(),
            core: Mutex::new(Core::new(settings)),
            preview: None,
            proof: None,
            issuer: None,
            store,
            vault,
            keys: tokio::sync::Mutex::new(KeyTable::default()),
            random: SystemRandom::new(),
            last_policy: Mutex::new(None),
            local_write: tokio::sync::Notify::new(),
        }
    }

    /// Create an isolated development gateway with a new in-memory store.
    /// Only loopback requests to the local worker may receive a test identity.
    ///
    /// # Errors
    /// The ephemeral store could not be initialized.
    pub async fn preview(
        settings: Settings,
        vault: Vault,
        selection: tokio::sync::watch::Receiver<ever_one_app_gateway_core::PreviewPerson>,
    ) -> Result<Self, crate::store::StoreError> {
        let mut shell = Self::new(settings, Store::ephemeral().await?, vault);
        shell.preview = Some(selection);
        Ok(shell)
    }

    /// Allow a second developer terminal to prove which process holds this
    /// particular folder. The core accepts only a direct local challenge.
    #[must_use]
    pub fn with_local_proof(
        mut self,
        key: [u8; 32],
        ready: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        self.proof = Some(LocalProof {
            key: zeroize::Zeroizing::new(key),
            ready,
        });
        self
    }

    /// Persist only the encrypted signing key table of this development folder.
    /// Sessions, the signed policy and test selections keep their own lifetimes.
    ///
    /// # Errors
    /// The shell is not a development preview or its existing keys cannot be opened.
    pub async fn with_preview_issuer(mut self, store: Store) -> Result<Self, StoreError> {
        if self.preview.is_none() || self.proof.is_none() {
            return Err(StoreError::Changed);
        }
        let Answered::Keys(table) = store.step(&StoreOp::KeysGet, &[]).await else {
            return Err(StoreError::Changed);
        };
        for key in &table.keys {
            self.vault.signer(key)?;
        }
        self.issuer = Some(store);
        Ok(self)
    }

    fn key_store(&self) -> &Store {
        self.issuer.as_ref().unwrap_or(&self.store)
    }

    pub(crate) fn local_proof(&self, head: &ever_one_app_gateway_core::Head) -> Option<String> {
        let proof = self.proof.as_ref()?;
        if proof.ready.has_changed().is_err() || !*proof.ready.borrow() {
            return None;
        }
        let key = &proof.key;
        let core = self.core();
        let challenge = core.preview_challenge(head)?;
        Some(ever_one_crypto::hmac_sha256_hex(
            key.as_ref(),
            format!("ever-one-dev-v1:{challenge}").as_bytes(),
        ))
    }

    pub(crate) fn preview_action(
        &self,
        control: &ever_one_app_gateway_core::PreviewControl,
        head: &ever_one_app_gateway_core::Head,
    ) -> Option<ever_one_app_gateway_core::PreviewAction> {
        self.preview.as_ref()?;
        self.core().preview_action(control, head)
    }

    #[cfg(unix)]
    pub(crate) const fn is_preview(&self) -> bool {
        self.preview.is_some()
    }

    /// Activate the private setup interlock before starting any listeners.
    /// The binding cannot subsequently be replaced or disabled.
    /// # Errors
    /// An enrollment was already configured.
    pub fn enroll(
        &self,
        enrollment: crate::store::Enrollment,
    ) -> Result<(), crate::store::StoreError> {
        self.enrollment
            .set(enrollment)
            .map_err(|_| crate::store::StoreError::Changed)
    }

    fn start_event(
        &self,
        event: Event,
        now: Millis,
        random: [u8; 64],
    ) -> (ever_one_app_gateway_core::Flow, Step) {
        match (&self.preview, event) {
            (Some(selection), Event::Request(head)) if self.enrollment.get().is_none() => {
                let person = if selection.has_changed().is_ok() {
                    selection.borrow().clone()
                } else {
                    ever_one_app_gateway_core::PreviewPerson::Visitor
                };
                self.core().start_preview(head, person, now, random)
            }
            (_, event) => self.core().start(event, now, random),
        }
    }

    /// Carries one event to its decision.
    ///
    /// # Errors
    /// [`ShellError`]: no decision could be had. Nothing was opened then.
    pub async fn event(
        &self,
        event: Event,
        now: Millis,
        outside: &mut impl Outside,
    ) -> Result<Decision, ShellError> {
        let mut active = if let Some(node) = self.enrollment.get() {
            Some(node.access.read().await)
        } else {
            None
        };
        let browser = matches!(event, Event::Request(_));
        let mut completing = None;
        let (event, claim) = match (self.enrollment.get(), event) {
            (Some(node), Event::Request(head)) if !node.claimed() => {
                let receipt = (head.method == "POST").then_some(node);
                (
                    Event::Claim {
                        head,
                        fingerprint: node.fingerprint.clone(),
                    },
                    receipt,
                )
            }
            (Some(node), Event::Request(head)) => (Event::enrolled(head, &node.home), None),
            (Some(node), Event::Probe(_) | Event::StillOpen(_)) if !node.claimed() => {
                return Ok(Decision::End {
                    code: "app_not_ready",
                });
            }
            (_, other) => (other, None),
        };
        let mut random = [0_u8; 64];
        self.random
            .fill(&mut random)
            .map_err(|_| ShellError::Random)?;
        let (mut flow, mut step) = self.start_event(event, now, random);
        let mut rounds: u8 = 0;
        loop {
            let needs = match step {
                Step::Done(decision) => {
                    if let Some(node) = claim
                        && matches!(&*decision,Decision::Answer(reply) if reply.status==200)
                    {
                        node.unlock();
                    }
                    self.note(&decision);
                    return Ok(*decision);
                }
                Step::Need(needs) => needs,
            };
            rounds = rounds.saturating_add(1);
            if rounds > MOST_ROUNDS {
                tracing::error!(rounds, "the core asks without end");
                return Err(ShellError::Rounds);
            }
            let mut answers = Vec::with_capacity(needs.len());
            for need in &needs {
                let revokes = match need {
                    Need::Store {
                        op: StoreOp::RecoveryUse { .. },
                        ..
                    } => true,
                    Need::Store {
                        op: StoreOp::PolicyPut { ends, .. },
                        ..
                    } => !ends.is_empty(),
                    _ => false,
                };
                if revokes
                    && completing.is_none()
                    && let Some(node) = self.enrollment.get()
                {
                    // Finish any concurrent reads before invalidating cached
                    // sessions. Never wait for a submitted body exclusively.
                    drop(active.take());
                    completing = Some(node.access.write().await);
                    if browser && !node.claimed() {
                        // The server owner reopened setup while this request
                        // was in flight. Its administrator is no longer valid.
                        answers.push(Answered::Stale);
                        continue;
                    }
                    // A client may disconnect while SQLite commits. Evict
                    // first so no old cache entry can survive an ambiguous
                    // outcome. A failed write just reloads the durable rows.
                    self.core().forget_sessions();
                }
                let answer = if rounds > ROUNDS {
                    Answered::Away
                } else if matches!(need, Need::Body { .. }) && self.enrollment.get().is_some() {
                    // Bound the caller's wait, never interrupt a durable
                    // operation between commit and local cache invalidation.
                    tokio::time::timeout(
                        std::time::Duration::from_secs(8),
                        self.need(need, outside),
                    )
                    .await
                    .unwrap_or(Answered::Away)
                } else {
                    self.need(need, outside).await
                };
                self.note_local(need, &answer);
                answers.push(answer);
            }
            step = self.core().resume(&mut flow, answers);
        }
    }

    /// A check only succeeds once the audit of its result is durable.
    pub(crate) async fn record_probe(&self, line: AuditLine) -> bool {
        matches!(
            self.store.step(&StoreOp::ProbeAudit, &[line]).await,
            Answered::Done
        )
    }

    /// The fields of the app's answer as the browser gets them (S2 section 2, step 11).
    #[must_use]
    pub fn answer(&self, rules: &AnswerRules, fields: &Fields) -> Fields {
        self.core().answer(rules, fields)
    }

    /// What the browser gets when the app gave no answer.
    #[must_use]
    pub fn trouble(&self, rules: &AnswerRules, what: Trouble) -> Reply {
        self.core().trouble(rules, what)
    }

    /// Takes what has ended out of the store. Returns how many rows went.
    ///
    /// # Errors
    /// [`StoreError`]: the store is away.
    pub async fn sweep(&self, now: Millis) -> Result<u64, StoreError> {
        self.store.sweep(now).await
    }

    /// Copies the store to `to` while it serves ([`Store::copy`]).
    ///
    /// # Errors
    /// [`StoreError`]: the copy cannot be made.
    pub async fn copy(&self, to: &std::path::Path) -> Result<(), StoreError> {
        self.store.copy(to).await
    }

    /// Seals again what a sealing key that is no longer the newest sealed. Returns how many values.
    ///
    /// # Errors
    /// [`StoreError`]: the store is away, or the keys were changed meanwhile.
    pub async fn seal_again(&self) -> Result<u64, StoreError> {
        self.store.seal_again(&self.vault).await
    }

    /// The gateway's control key and what signs with it (decision 27, L3): the one in the store, or a new one
    /// that the store keeps. Of two copies that make one at once, the store keeps the first, and both sign
    /// with it.
    ///
    /// # Errors
    /// [`LinkError`]: the store is away, or the key cannot be made or opened.
    pub async fn control(&self, now: Millis) -> Result<(ControlKey, Es256Signer), LinkError> {
        let key = if let Some(key) = self.store.control_key().await? {
            key
        } else {
            let made = self.vault.make_control_key(now)?;
            let kept = self.store.keep_control_key(&made).await?;
            if kept.id == made.id {
                tracing::info!(key = %kept.id, "a control key was made");
            }
            kept
        };
        let signer = self.vault.control_signer(&key)?;
        Ok((key, signer))
    }

    /// The version of the policy in force; `None` without one.
    ///
    /// # Errors
    /// [`StoreError`]: the store is away.
    pub async fn policy_version(&self) -> Result<Option<u64>, StoreError> {
        self.store.policy_version().await
    }

    fn note_local(&self, need: &Need, answer: &Answered) {
        if matches!(answer, Answered::Done)
            && matches!(
                need,
                Need::Store {
                    op: StoreOp::PolicyPut { .. },
                    ..
                }
            )
        {
            self.local_write.notify_one();
        }
    }

    pub(crate) async fn local_write(&self) {
        self.local_write.notified().await;
    }

    /// Read the signed marker and history from one consistent snapshot.
    pub(crate) async fn for_delivery(
        &self,
    ) -> Result<Option<Box<ever_one_app_gateway_core::KeptPolicy>>, StoreError> {
        match self
            .store
            .step(&StoreOp::PolicyGet { newer_than: 0 }, &[])
            .await
        {
            Answered::Policy(policy) => Ok(policy),
            _ => Err(StoreError::Slow),
        }
    }

    /// What was refused since the last policy that was taken.
    ///
    /// # Errors
    /// [`StoreError::Slow`]: the store did not answer.
    pub async fn refusals(&self) -> Result<Option<Refusals>, StoreError> {
        match self.store.step(&StoreOp::PolicyRefusals, &[]).await {
            Answered::Refusals(refusals) => Ok(refusals),
            _ => Err(StoreError::Slow),
        }
    }

    /// The next report, numbered by the store ([`Store::report`]).
    ///
    /// # Errors
    /// [`StoreError`]: the store is away.
    pub async fn report(
        &self,
        at: Millis,
        make: &(dyn Fn(u64) -> String + Sync),
    ) -> Result<(u64, String), StoreError> {
        self.store.report(at, make).await
    }

    /// The last decision about a policy document: taken, refused, or one in the store that this copy cannot
    /// read (with both versions). From the link as from the timer.
    #[must_use]
    pub fn last_policy(&self) -> Option<Value> {
        self.last_policy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn note(&self, decision: &Decision) {
        let about_policy = matches!(
            decision,
            Decision::PolicyTaken { .. }
                | Decision::PolicyRefused { .. }
                | Decision::PolicyUnreadable { .. }
        );
        if about_policy && let Ok(value) = serde_json::to_value(decision) {
            *self
                .last_policy
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(value);
        }
    }

    /// The core is used for a moment only, never across a wait.
    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn need(&self, need: &Need, outside: &mut impl Outside) -> Answered {
        match need {
            Need::Store { op, audit } => match op {
                StoreOp::KeysGet | StoreOp::KeysPut { .. } => {
                    self.key_store().step(op, audit).await
                }
                _ => self.store.step(op, audit).await,
            },
            Need::Sign { key, text } => self.sign(key, text.as_bytes()).await,
            Need::MakeKey => match self.vault.make_key() {
                Ok((x, y, sealed)) => Answered::Key { x, y, sealed },
                Err(error) => {
                    tracing::warn!(%error, "no new key");
                    Answered::Away
                }
            },
            Need::Verify {
                key,
                signature,
                text,
            } => Answered::Verified(verifies(key, &signature.0, &text.0)),
            Need::Parts { digests } => Answered::Parts(outside.parts(digests).await),
            Need::Body { limit } => Answered::Body(outside.body(*limit).await),
        }
    }

    /// Signs with the key of this id. The store is asked again when the id is not known here yet.
    async fn sign(&self, id: &str, text: &[u8]) -> Answered {
        let mut keys = self.keys.lock().await;
        if !keys.keys.iter().any(|key| key.id == id) {
            match self.key_store().step(&StoreOp::KeysGet, &[]).await {
                Answered::Keys(table) => *keys = table,
                _ => return Answered::Away,
            }
        }
        let Some(key) = keys.keys.iter().find(|key| key.id == id) else {
            tracing::warn!(
                key = id,
                "a signature with a key that the store does not have"
            );
            return Answered::Away;
        };
        let signer = match self.vault.signer(key) {
            Ok(signer) => signer,
            Err(error) => {
                tracing::warn!(%error, key = id, "the key does not open");
                return Answered::Away;
            }
        };
        if let Ok(signature) = signer.sign(text) {
            Answered::Signature(signature.to_vec())
        } else {
            tracing::warn!(key = id, "no signature");
            Answered::Away
        }
    }
}

/// Whether `signature` is one of this public key over `text`. A key that cannot be read signed nothing.
fn verifies(key: &Map<String, Value>, signature: &[u8], text: &[u8]) -> bool {
    let key = Es256PublicKey::from_jwk(&Value::Object(key.clone()));
    key.is_some_and(|key| key.verifies(text, signature))
}
