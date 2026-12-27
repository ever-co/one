//! `ever-now-ledger` — the double-entry money ledger.
//!
//! Every movement of money is recorded here as an **entry** made of **postings** that sum to zero.
//! Nothing is ever edited or deleted; a mistake is corrected by posting its reverse, so the history
//! of what was believed at each moment survives alongside the correction.
//!
//! # What is guaranteed, and by whom
//!
//! | Guarantee | Enforced by |
//! |---|---|
//! | Append-only | Postgres triggers that raise on `UPDATE`/`DELETE` |
//! | Postings sum to zero | A deferred constraint trigger, checked at commit |
//! | One currency per entry | A deferred constraint trigger |
//! | History is not silently altered | A hash chain, verified by [`verify`] |
//!
//! The database enforces the first three because the code that writes to a ledger gets written many
//! times by many hands, and rules that live only in that code are rules that eventually get missed.
//! The hash chain is **detection**, not prevention — the triggers do the preventing; the chain
//! catches an alteration made around them, at the database level.
//!
//! # Using it
//!
//! An entry is posted inside the caller's transaction, alongside the domain change that caused it
//! and the outbox row that announces it. All three commit together or none of them do.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod entity;

use ever_one_core::{Currency, Money, OneError, Result};

pub use crate::entity::{PlatformEntity, Rail};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};
use ulid::Ulid;

/// A single leg of an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posting {
    /// The account key, e.g. `seller:01J9…`, `fees:ever`, `gateway:stripe`.
    pub account: String,
    /// Signed. Debit positive, credit negative; an entry's postings must cancel.
    pub amount: Money,
}

impl Posting {
    /// A debit — money into this account.
    #[must_use]
    pub fn debit(account: impl Into<String>, amount: Money) -> Self {
        Self {
            account: account.into(),
            amount,
        }
    }

    /// A credit — money out of this account.
    ///
    /// # Errors
    /// [`OneError::Money`] if the amount cannot be negated (only `i64::MIN`).
    pub fn credit(account: impl Into<String>, amount: Money) -> Result<Self> {
        let negated = Money::zero(amount.currency()).checked_sub(amount)?;
        Ok(Self {
            account: account.into(),
            amount: negated,
        })
    }
}

/// An entry, before it is written.
#[derive(Debug, Clone)]
pub struct NewEntry {
    /// What happened, e.g. `bid.captured`.
    pub kind: String,
    /// The domain object that caused it. Deliberately a string, not a foreign key: plugins own
    /// their own tables and the ledger must not depend on any of them.
    pub reference: Option<String>,
    /// The legal entity that is merchant of record for this event. Required at construction so that
    /// forgetting it is a compile error, never a default: once the entity changes, "which entity
    /// took this money" is two different tax filings.
    pub platform_entity: PlatformEntity,
    /// The payment rail that moved the money, when one did. `None` means an internal
    /// reclassification that touched no rail — and the database refuses an entry that posts to
    /// `rail:funds` without naming one.
    pub rail: Option<Rail>,
    /// A typed, opaque reference to the evidence that this settlement was performed as agreed — an
    /// attestation's identifier, never the attestation.
    ///
    /// Nothing writes it yet, and it is built anyway: *the ledger is append-only, so adding fields
    /// to it later is the expensive migration*. The field exists so that when an autonomous
    /// settlement needs to point at its delivery evidence (a meter heartbeat, say), that evidence
    /// can be committed to by the hash chain rather than filed beside it.
    ///
    /// `None` on every entry Ever writes today, and `None` is genuinely absent: [`hash_entry`]
    /// skips the field when it is `None`, so entries written before this field existed still
    /// verify against the algorithm that produced them. An empty string is refused by
    /// [`NewEntry::validate`] rather than accepted as a synonym for absence, so the two can never
    /// be a distinction the hash makes and a reader does not.
    pub attestation_ref: Option<String>,
    /// The legs. Must sum to zero, in one currency.
    pub postings: Vec<Posting>,
}

impl NewEntry {
    /// Builds an entry for the entity that is merchant of record for it.
    #[must_use]
    pub fn new(
        kind: impl Into<String>,
        platform_entity: PlatformEntity,
        postings: Vec<Posting>,
    ) -> Self {
        Self {
            kind: kind.into(),
            reference: None,
            platform_entity,
            rail: None,
            attestation_ref: None,
            postings,
        }
    }

    /// Attaches the causing object's identifier.
    #[must_use]
    pub fn with_reference(mut self, reference: impl Into<String>) -> Self {
        self.reference = Some(reference.into());
        self
    }

    /// Names the rail that moved the money.
    #[must_use]
    pub fn via_rail(mut self, rail: Rail) -> Self {
        self.rail = Some(rail);
        self
    }

    /// Attaches the delivery-attestation reference for this settlement.
    ///
    /// A builder like the two above rather than an argument to [`NewEntry::new`], and that is the
    /// whole reason the field could land in a hashed, append-only table without touching a single
    /// existing call site: every entry in the codebase is built as `new(..)` and then narrowed,
    /// so a field nobody attaches stays `None` and hashes as though it did not exist.
    #[must_use]
    pub fn with_attestation(mut self, attestation_ref: impl Into<String>) -> Self {
        self.attestation_ref = Some(attestation_ref.into());
        self
    }

    /// Checks the entry balances before it reaches the database.
    ///
    /// The database checks this too, and its check is the one that counts. This one exists so the
    /// error arrives with the caller's context attached rather than as a trigger message from
    /// three layers down.
    ///
    /// # Errors
    /// [`OneError::Money`] if the entry is empty, mixes currencies, or does not sum to zero.
    pub fn validate(&self) -> Result<()> {
        // A blank attestation is refused rather than normalised, because the hash treats `None`
        // as "this field is not part of the hash at all" and `Some("")` as a hashed empty
        // segment. Two entries that mean the same thing would then carry different hashes, and
        // the one that reads as "no attestation" to every human would be the one that changed the
        // chain. Refuse the ambiguity at the door; the CHECK constraint on the column says the
        // same thing to a writer that never passes through here.
        if let Some(reference) = self.attestation_ref.as_ref()
            && reference.trim().is_empty()
        {
            return Err(OneError::money(format!(
                "entry `{}` carries a blank attestation_ref: leave it unset instead",
                self.kind
            )));
        }
        let Some(first) = self.postings.first() else {
            return Err(OneError::money("an entry must have at least one posting"));
        };
        let currency = first.amount.currency();

        let mut total = Money::zero(currency);
        for posting in &self.postings {
            if posting.amount.currency() != currency {
                return Err(OneError::money(format!(
                    "entry `{}` mixes {} and {}",
                    self.kind,
                    currency,
                    posting.amount.currency()
                )));
            }
            total = total.checked_add(posting.amount)?;
        }

        if !total.is_zero() {
            return Err(OneError::money(format!(
                "entry `{}` does not balance: postings sum to {total}",
                self.kind
            )));
        }
        Ok(())
    }
}

/// A written entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRecord {
    /// Database identity.
    pub id: i64,
    /// The entry's ULID — also the idempotency key of the action that caused it.
    pub ulid: Ulid,
    /// This entry's hash, which its successor commits to.
    pub hash: String,
}

/// Computes an entry's hash.
///
/// Covers the predecessor's hash and every field that describes the money — including the
/// platform entity and the rail, because "who was merchant of record" and "which rail moved it"
/// are exactly the facts a tamperer would want to rewrite after an entity switch. Postings are
/// hashed in the order given, which is why the writer preserves that order.
///
/// **`attestation_ref` is hashed only when it is present, and that asymmetry is deliberate.** Every
/// other field is written unconditionally, `rail` included — an absent rail contributes an empty
/// segment between two separators. Doing the same for the attestation would have added a separator
/// byte to EVERY entry, so every hash already on the books would have stopped matching its row the
/// moment this field was added, and `verify` would have reported the whole ledger broken from its
/// first entry. A field appended only when it exists is the one shape that lets an append-only,
/// hash-chained table grow a column without a re-baseline (the field is there early precisely so
/// that no mechanism that could rewrite history is ever needed).
fn hash_entry(
    prev_hash: &str,
    ulid: &Ulid,
    kind: &str,
    platform_entity: &PlatformEntity,
    rail: Option<&Rail>,
    attestation_ref: Option<&str>,
    postings: &[Posting],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(ulid.to_string().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(kind.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(platform_entity.as_str().as_bytes());
    hasher.update(b"\x1f");
    hasher.update(rail.map_or("", |rail| rail.as_str()).as_bytes());
    if let Some(attestation) = attestation_ref {
        hasher.update(b"\x1f");
        hasher.update(attestation.as_bytes());
    }
    for posting in postings {
        // A separator that cannot appear in the fields, so "ab|c" and "a|bc" cannot collide.
        hasher.update(b"\x1e");
        hasher.update(posting.account.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(posting.amount.minor().to_le_bytes());
        hasher.update(b"\x1f");
        hasher.update(posting.amount.currency().code().as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// One posting reduced to the three facts that decide whether two entries move the same money:
/// which account, how much, in which currency.
///
/// The currency is its **code**, not a parsed [`Currency`]. A comparison against an entry already
/// on the books must not depend on this build knowing every code the schema allows (the two are
/// kept apart deliberately) — an unknown code compares as the string it is.
type Leg = (String, i64, String);

/// A canonical fingerprint of what an entry does with money.
///
/// This is what makes a replay a replay. `(kind, reference)` only says two calls claim one
/// idempotency key; this says they are the same *action*. Without it the ledger handed the first
/// caller's entry to the second, whose own money then never posted while the call reported
/// success — which is how two plugins minting a reference from one caller key produced a purchase
/// that charged nobody.
///
/// Legs are sorted first, so the order a mapping happens to emit them in — a presentation detail —
/// cannot make a genuine retry look like a different movement.
///
/// **This is not the same mechanism as a plugin's request fingerprint, and neither replaces the
/// other.** `ever_one_core::idempotency` compares what the CALLER ASKED before a domain layer hands
/// back a stored response; this compares what the MONEY DOES before the ledger hands back a stored
/// entry. This one is defence in depth and stays — but it is unreachable by a request that never
/// becomes money: a domain replay returns empty effects, so the host applies nothing and `post` is
/// never called. Removing either on the grounds that "the other already checks it" reopens a hole.
///
/// **Deliberately not covered: the platform entity and the rail.** Both are host configuration
/// read at post time rather than anything the caller asked for, and a retry that crosses an entity
/// switch or a rail change is still the same money already booked. Refusing it would strand a
/// legitimate retry while protecting nothing: the original entry already records what was in force
/// when the money actually moved, which is the fact that matters later.
fn fingerprint(kind: &str, legs: &[Leg]) -> String {
    let mut canonical: Vec<&Leg> = legs.iter().collect();
    canonical.sort_unstable();

    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    for (account, minor, currency) in canonical {
        // The same separators as `hash_entry`, for the same reason: "ab"/"c" must not hash as
        // "a"/"bc".
        hasher.update(b"\x1e");
        hasher.update(account.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(minor.to_le_bytes());
        hasher.update(b"\x1f");
        hasher.update(currency.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// The legs of an entry that has not been written yet.
fn legs_of(postings: &[Posting]) -> Vec<Leg> {
    postings
        .iter()
        .map(|posting| {
            (
                posting.account.clone(),
                posting.amount.minor(),
                posting.amount.currency().code().to_owned(),
            )
        })
        .collect()
}

/// The legs of an entry already on the books.
///
/// No `ORDER BY`: [`fingerprint`] sorts, so the stored leg order is not load-bearing here the way
/// it is for [`hash_entry`].
async fn recorded_legs(conn: &mut PgConnection, entry_id: i64) -> Result<Vec<Leg>> {
    let rows = sqlx::query(
        "SELECT a.key, p.amount_minor, p.currency
         FROM ledger_posting p JOIN ledger_account a ON a.id = p.account_id
         WHERE p.entry_id = $1",
    )
    .bind(entry_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(upstream)?;

    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("key").map_err(upstream)?,
                row.try_get("amount_minor").map_err(upstream)?,
                row.try_get("currency").map_err(upstream)?,
            ))
        })
        .collect()
}

/// The refusal when a reference is already claimed by an entry that moved different money.
///
/// Names the entry so the two movements can be put side by side: the question an operator has is
/// always "which one is real?", and it cannot be answered from an error that only says "collision".
///
/// **The reference is labelled, not quoted.** Every reference in this system is built around the
/// caller's idempotency key (`bid:{key}:capture`, `claim:{key}:settle`, or the bare key), and this
/// message reaches a stranger verbatim — the API maps an apply failure straight to a `409` body.
/// A key is caller-chosen opaque data, so echoing it hands one caller another caller's secret and
/// writes it to every log sink behind them. The label is stable, so two reports of the same
/// collision still match each other.
fn reference_collision(kind: &str, reference: &str, entry_id: i64) -> OneError {
    let label = key_label(reference);
    OneError::money(format!(
        "`{kind}` reference {label} is already claimed by ledger entry {entry_id}, which moved \
         different money — refusing to answer this request with an unrelated entry. Two callers \
         minted one reference; whatever builds them is not making them unique."
    ))
}

/// A stable, non-reversible label for a caller-chosen reference (Ever Now's `key_label`): the
/// first 12 hex characters of its SHA-256, so two reports of one collision match without
/// echoing the reference itself.
#[must_use]
pub fn key_label(reference: &str) -> String {
    let digest = hex::encode(Sha256::digest(reference.as_bytes()));
    format!("key#{}", digest.get(..12).unwrap_or(&digest))
}

/// Posts an entry inside the caller's transaction.
///
/// Takes `&mut PgConnection` so it can only be called with a transaction the caller controls — the
/// domain change, this entry and the outbox row commit together or not at all.
///
/// # Errors
/// [`OneError::Money`] if the entry does not balance, or if its `(kind, reference)` is already
/// claimed by an entry that moved **different** money — a collision, not a replay.
/// [`OneError::Upstream`] on a storage failure, [`OneError::NotFound`] if an account key does
/// not exist.
pub async fn post(tx: &mut PgConnection, entry: &NewEntry) -> Result<EntryRecord> {
    entry.validate()?;

    // Serialise writers with a transaction-scoped advisory lock, THEN read the tail.
    //
    // The previous design locked the tail row itself (`ORDER BY id DESC LIMIT 1 FOR UPDATE`),
    // and it forked under real concurrency: a second writer blocks on the OLD tail row — the
    // new entry is invisible to its snapshot — and when the lock frees it happily builds on the
    // predecessor's predecessor. Two entries then share one `prev_hash`, and verification is
    // right to call the history broken. Found by the auction's racing-bids tests, which are the
    // first code to post ledger entries concurrently.
    //
    // The advisory lock has no such gap: it guards the *operation*, not a row, and the tail read
    // below is a new statement that sees everything committed before the lock was granted. It
    // also covers the empty-table case a row lock never could.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('ever_ledger_tail'))")
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    let prev_hash: String = sqlx::query("SELECT hash FROM ledger_entry ORDER BY id DESC LIMIT 1")
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?
        .map_or_else(String::new, |row| row.try_get("hash").unwrap_or_default());

    // ── Idempotency ──────────────────────────────────────────────────────────
    //
    // A replayed money command must return the ORIGINAL entry, not post a second one. Every
    // `MoneyCommand` carries an `idempotency_key` and `plugin-host::apply` threads it into
    // `reference`, but until 20260830120000 nothing enforced it: `ulid` is UNIQUE and mints fresh
    // on every call, so it could never fire on a replay.
    //
    // What made the gap dangerous rather than obvious is that a duplicate was BALANCED — the same
    // four legs summing to zero, a valid hash link, every deferred CHECK satisfied. Balance is not
    // idempotency, and nothing that only checks balance can see a double-booked fee.
    //
    // Safe to read-then-write here because the advisory lock above serialises writers, empty
    // table included. The unique index stays as the backstop a lock cannot be: if a future edit
    // weakens the serialisation, the second INSERT fails loudly instead of writing a silent
    // second entry.
    if let Some(reference) = entry.reference.as_ref() {
        let existing = sqlx::query(
            "SELECT e.id, e.ulid, e.hash FROM ledger_idempotency i
             JOIN ledger_entry e ON e.id = i.entry_id
             WHERE i.kind = $1 AND i.reference = $2",
        )
        .bind(&entry.kind)
        .bind(reference)
        .fetch_optional(&mut *tx)
        .await
        .map_err(upstream)?;

        if let Some(row) = existing {
            let id: i64 = row.try_get("id").map_err(upstream)?;

            // Is this the same REQUEST, or only the same key? Returning the original is right
            // exactly when the two are the same action, and nothing above establishes that: the
            // lookup compares a kind and a string. A reference minted by two different callers
            // would otherwise land here and walk away with an entry that moved somebody else's
            // money, reporting success on a movement that never happened. Compared, never assumed.
            let booked = recorded_legs(&mut *tx, id).await?;
            if fingerprint(&entry.kind, &booked)
                != fingerprint(&entry.kind, &legs_of(&entry.postings))
            {
                return Err(reference_collision(&entry.kind, reference, id));
            }

            let ulid_text: String = row.try_get("ulid").map_err(upstream)?;
            let hash: String = row.try_get("hash").map_err(upstream)?;
            let ulid = Ulid::from_string(&ulid_text).map_err(|_| {
                OneError::invalid(format!("ledger entry {id} has an unparseable ulid"))
            })?;
            return Ok(EntryRecord { id, ulid, hash });
        }
    }

    let ulid = Ulid::new();
    let hash = hash_entry(
        &prev_hash,
        &ulid,
        &entry.kind,
        &entry.platform_entity,
        entry.rail.as_ref(),
        entry.attestation_ref.as_deref(),
        &entry.postings,
    );

    let id: i64 = sqlx::query(
        "INSERT INTO ledger_entry (ulid, kind, reference, prev_hash, hash, platform_entity, rail,
                                   attestation_ref)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(ulid.to_string())
    .bind(&entry.kind)
    .bind(&entry.reference)
    .bind(&prev_hash)
    .bind(&hash)
    .bind(entry.platform_entity.as_str())
    .bind(entry.rail.as_ref().map(Rail::as_str))
    .bind(&entry.attestation_ref)
    .fetch_one(&mut *tx)
    .await
    .map_err(upstream)?
    .try_get("id")
    .map_err(upstream)?;

    // Claim the key in the SAME transaction as the entry, so the two can never disagree: either
    // both exist or neither does. The primary key is the backstop should the serialisation above
    // ever weaken: the second INSERT fails loudly instead of writing a silent second entry.
    if let Some(reference) = entry.reference.as_ref() {
        sqlx::query(
            "INSERT INTO ledger_idempotency (kind, reference, entry_id) VALUES ($1, $2, $3)",
        )
        .bind(&entry.kind)
        .bind(reference)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    }

    for posting in &entry.postings {
        let account_id: i64 = sqlx::query("SELECT id FROM ledger_account WHERE key = $1")
            .bind(&posting.account)
            .fetch_optional(&mut *tx)
            .await
            .map_err(upstream)?
            .ok_or_else(|| OneError::not_found(format!("ledger account `{}`", posting.account)))?
            .try_get("id")
            .map_err(upstream)?;

        sqlx::query(
            "INSERT INTO ledger_posting (entry_id, account_id, amount_minor, currency)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(account_id)
        .bind(posting.amount.minor())
        .bind(posting.amount.currency().code())
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    }

    Ok(EntryRecord { id, ulid, hash })
}

/// Appends the exact inverse of one immutable entry.
///
/// This is intentionally a stored-entry operation rather than a business-formula operation. A
/// terminal provider refusal can arrive after fee policy changes; recomputing the old settlement
/// from the new rates would not reverse what was actually booked. Reading the source postings and
/// negating each one makes exactness structural.
///
/// `expected_kind` and `owner_prefix` are authority guards supplied by the plugin host. They stop a
/// stale or tampered worker payload from reversing a different entry merely because it guessed a
/// database id.
///
/// # Errors
/// [`OneError::NotFound`] if `source_entry_id` does not exist; [`OneError::Forbidden`] if its kind
/// or reference is outside the expected plugin-owned movement; [`OneError::Money`] if a stored
/// amount cannot be negated; [`OneError::Upstream`] on storage failure.
pub async fn reverse_entry(
    tx: &mut PgConnection,
    source_entry_id: i64,
    expected_kind: &str,
    owner_prefix: &str,
    reversal_kind: &str,
) -> Result<EntryRecord> {
    let row = sqlx::query(
        "SELECT ulid, kind, reference, platform_entity, rail
           FROM ledger_entry
          WHERE id = $1",
    )
    .bind(source_entry_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(upstream)?
    .ok_or_else(|| OneError::not_found(format!("ledger entry {source_entry_id}")))?;

    let source_ulid: String = row.try_get("ulid").map_err(upstream)?;
    let source_kind: String = row.try_get("kind").map_err(upstream)?;
    let source_reference: Option<String> = row.try_get("reference").map_err(upstream)?;
    let entity_key: String = row.try_get("platform_entity").map_err(upstream)?;
    let rail_key: Option<String> = row.try_get("rail").map_err(upstream)?;
    let source_reference = source_reference.ok_or_else(|| {
        OneError::forbidden(format!(
            "ledger entry {source_entry_id} has no plugin-owned reference and cannot be reversed"
        ))
    })?;
    if source_kind != expected_kind || !source_reference.starts_with(owner_prefix) {
        return Err(OneError::forbidden(format!(
            "ledger entry {source_entry_id} is `{source_kind}` with a reference outside the \
             expected owner; refusing compensation requested as `{expected_kind}`"
        )));
    }

    let entity = PlatformEntity::new(entity_key)?;
    let rail = rail_key.map(Rail::new).transpose()?;
    let rows = sqlx::query(
        "SELECT a.key, p.amount_minor, p.currency
           FROM ledger_posting p
           JOIN ledger_account a ON a.id = p.account_id
          WHERE p.entry_id = $1
          ORDER BY p.id",
    )
    .bind(source_entry_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(upstream)?;
    let mut postings = Vec::with_capacity(rows.len());
    for posting in rows {
        let account: String = posting.try_get("key").map_err(upstream)?;
        let minor: i64 = posting.try_get("amount_minor").map_err(upstream)?;
        let code: String = posting.try_get("currency").map_err(upstream)?;
        let currency = Currency::from_code(&code)?;
        let amount = Money::zero(currency).checked_sub(Money::from_minor(minor, currency))?;
        postings.push(Posting { account, amount });
    }

    let mut reversal = NewEntry::new(reversal_kind, entity, postings)
        .with_reference(format!("{source_reference}:reversed:{source_ulid}"));
    if let Some(rail) = rail {
        reversal = reversal.via_rail(rail);
    }
    post(tx, &reversal).await
}

/// What [`post_batch`] did: how many entries it wrote, and how many it skipped as already posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchReport {
    /// Entries written by this call.
    pub posted: u64,
    /// Entries skipped because their `(kind, reference)` was already claimed — a rerun, not an
    /// error.
    pub skipped: u64,
}

/// Posts many entries in one transaction, through the same chain as [`post`].
///
/// Exists for bulk paths — the corpus seeder, a future import — where [`post`]'s
/// row-at-a-time round trips would take hours for what is one sequential hash walk plus four
/// `UNNEST` inserts. Everything that makes [`post`] trustworthy is kept, by construction rather
/// than by copy: the **same** [`hash_entry`], the same advisory lock (taken once), the same
/// "accounts must already exist" contract, and the same idempotency table — an entry whose
/// `(kind, reference)` is already claimed **by an entry that booked the same money** is skipped,
/// so a rerun of the same batch is a no-op rather than a fork, while a reference claimed by a
/// *different* movement is refused instead of silently swallowing this one. Entries without a
/// reference cannot be deduplicated and are always posted; a bulk caller should reference
/// everything.
///
/// Insertion order is pinned with `WITH ORDINALITY … ORDER BY ordinality` so the serial ids come
/// out in chain order. If that ever stopped holding, [`verify`] — which walks by id — would call
/// the history broken loudly rather than let a mis-ordered chain pass.
///
/// # Errors
/// [`OneError::Money`] if any entry does not balance, or if any entry's `(kind, reference)` is
/// already claimed by an entry that moved different money. [`OneError::NotFound`] if any account
/// is missing (named in the error), [`OneError::Upstream`] on a storage failure.
#[expect(
    clippy::too_many_lines,
    reason = "one sequential chain walk; splitting it would scatter the order the chain depends on"
)]
pub async fn post_batch(tx: &mut PgConnection, entries: &[NewEntry]) -> Result<BatchReport> {
    if entries.is_empty() {
        return Ok(BatchReport::default());
    }
    for entry in entries {
        entry.validate()?;
    }

    // One advisory lock for the whole batch: the chain is a single sequential structure, and the
    // batch IS one long append. Holding it for the duration serialises against live writers the
    // same way a single post() does — they wait, then build on this batch's tail.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('ever_ledger_tail'))")
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    let mut prev_hash: String =
        sqlx::query("SELECT hash FROM ledger_entry ORDER BY id DESC LIMIT 1")
            .fetch_optional(&mut *tx)
            .await
            .map_err(upstream)?
            .map_or_else(String::new, |row| row.try_get("hash").unwrap_or_default());

    // ── Which references are already claimed? ────────────────────────────────
    // One round trip instead of one per entry. Safe under the advisory lock for the same reason
    // post()'s read-then-write is.
    let refs: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.reference.clone())
        .collect();
    let mut claimed: std::collections::HashMap<(String, String), i64> =
        std::collections::HashMap::new();
    for chunk in refs.chunks(10_000) {
        let rows = sqlx::query(
            "SELECT kind, reference, entry_id FROM ledger_idempotency WHERE reference = ANY($1)",
        )
        .bind(chunk)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        for row in rows {
            claimed.insert(
                (
                    row.try_get("kind").map_err(upstream)?,
                    row.try_get("reference").map_err(upstream)?,
                ),
                row.try_get("entry_id").map_err(upstream)?,
            );
        }
    }

    // ── What did the claiming entries actually book? ─────────────────────────
    //
    // A claimed reference is a rerun only if the entry behind it moved the SAME money; otherwise
    // two callers minted one reference and skipping would drop a real movement in silence. Fetched
    // in one round trip rather than one per skipped entry, because rerunning a seeded corpus skips
    // thousands and this path exists to avoid exactly that.
    let colliding: Vec<i64> = entries
        .iter()
        .filter_map(|entry| {
            let reference = entry.reference.clone()?;
            claimed.get(&(entry.kind.clone(), reference)).copied()
        })
        .collect();
    let mut booked: std::collections::HashMap<i64, Vec<Leg>> = std::collections::HashMap::new();
    for chunk in colliding.chunks(10_000) {
        let rows = sqlx::query(
            "SELECT p.entry_id, a.key, p.amount_minor, p.currency
             FROM ledger_posting p JOIN ledger_account a ON a.id = p.account_id
             WHERE p.entry_id = ANY($1)",
        )
        .bind(chunk)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        for row in rows {
            let entry_id: i64 = row.try_get("entry_id").map_err(upstream)?;
            booked.entry(entry_id).or_default().push((
                row.try_get("key").map_err(upstream)?,
                row.try_get("amount_minor").map_err(upstream)?,
                row.try_get("currency").map_err(upstream)?,
            ));
        }
    }

    // ── Account ids, resolved once ───────────────────────────────────────────
    let mut account_ids: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut wanted: Vec<String> = entries
        .iter()
        .flat_map(|entry| entry.postings.iter().map(|posting| posting.account.clone()))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    for chunk in wanted.chunks(10_000) {
        let rows = sqlx::query("SELECT id, key FROM ledger_account WHERE key = ANY($1)")
            .bind(chunk)
            .fetch_all(&mut *tx)
            .await
            .map_err(upstream)?;
        for row in rows {
            account_ids.insert(
                row.try_get("key").map_err(upstream)?,
                row.try_get("id").map_err(upstream)?,
            );
        }
    }
    if let Some(missing) = wanted.iter().find(|key| !account_ids.contains_key(*key)) {
        return Err(OneError::not_found(format!("ledger account `{missing}`")));
    }

    // ── The chain walk, in memory ────────────────────────────────────────────
    let mut ulids = Vec::new();
    let mut kinds = Vec::new();
    let mut references = Vec::new();
    let mut prev_hashes = Vec::new();
    let mut hashes = Vec::new();
    let mut entities = Vec::new();
    let mut rails = Vec::new();
    // `Option<String>` per row like `rails` beside it, and NULL for every entry Ever writes today —
    // the column exists ahead of its first writer.
    let mut attestations: Vec<Option<String>> = Vec::new();
    // Postings, flattened; `posting_batch_index` says which batch row each belongs to.
    let mut posting_batch_index = Vec::new();
    let mut posting_accounts = Vec::new();
    let mut posting_amounts = Vec::new();
    let mut posting_currencies = Vec::new();
    let mut skipped = 0_u64;

    for entry in entries {
        if let Some(reference) = entry.reference.as_ref()
            && let Some(&entry_id) = claimed.get(&(entry.kind.clone(), reference.clone()))
        {
            // An entry whose postings could not be read at all fingerprints as empty and so
            // differs from anything real — a missing comparison must refuse, never wave through.
            let already: &[Leg] = booked.get(&entry_id).map_or(&[], Vec::as_slice);
            if fingerprint(&entry.kind, already)
                != fingerprint(&entry.kind, &legs_of(&entry.postings))
            {
                return Err(reference_collision(&entry.kind, reference, entry_id));
            }
            skipped += 1;
            continue;
        }
        let ulid = Ulid::new();
        let hash = hash_entry(
            &prev_hash,
            &ulid,
            &entry.kind,
            &entry.platform_entity,
            entry.rail.as_ref(),
            entry.attestation_ref.as_deref(),
            &entry.postings,
        );
        let index = i64::try_from(ulids.len()).map_err(|_| OneError::money("batch too large"))?;
        ulids.push(ulid.to_string());
        kinds.push(entry.kind.clone());
        references.push(entry.reference.clone());
        prev_hashes.push(prev_hash.clone());
        hashes.push(hash.clone());
        entities.push(entry.platform_entity.as_str().to_owned());
        rails.push(entry.rail.as_ref().map(|rail| rail.as_str().to_owned()));
        attestations.push(entry.attestation_ref.clone());
        for posting in &entry.postings {
            posting_batch_index.push(index);
            posting_accounts.push(account_ids[&posting.account]);
            posting_amounts.push(posting.amount.minor());
            posting_currencies.push(posting.amount.currency().code().to_owned());
        }
        prev_hash = hash;
    }
    let posted = u64::try_from(ulids.len()).unwrap_or(u64::MAX);
    if ulids.is_empty() {
        return Ok(BatchReport { posted: 0, skipped });
    }

    // ── Entries — ordered, ids mapped back by batch position ─────────────────
    let rows = sqlx::query(
        "INSERT INTO ledger_entry (ulid, kind, reference, prev_hash, hash, platform_entity, rail,
                                   attestation_ref)
         SELECT u, k, r, p, h, e, ra, at
         FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[],
                     $7::text[], $8::text[]) WITH ORDINALITY AS t(u, k, r, p, h, e, ra, at,
                                                                  ordinality)
         ORDER BY ordinality
         RETURNING id",
    )
    .bind(&ulids)
    .bind(&kinds)
    .bind(&references)
    .bind(&prev_hashes)
    .bind(&hashes)
    .bind(&entities)
    .bind(&rails)
    .bind(&attestations)
    .fetch_all(&mut *tx)
    .await
    .map_err(upstream)?;
    let mut entry_ids = Vec::with_capacity(rows.len());
    for row in rows {
        entry_ids.push(row.try_get::<i64, _>("id").map_err(upstream)?);
    }

    // ── Idempotency claims ───────────────────────────────────────────────────
    let mut claim_kinds = Vec::new();
    let mut claim_refs = Vec::new();
    let mut claim_entry_ids = Vec::new();
    for (index, reference) in references.iter().enumerate() {
        if let Some(reference) = reference {
            claim_kinds.push(kinds[index].clone());
            claim_refs.push(reference.clone());
            claim_entry_ids.push(entry_ids[index]);
        }
    }
    if !claim_kinds.is_empty() {
        sqlx::query(
            "INSERT INTO ledger_idempotency (kind, reference, entry_id)
             SELECT * FROM UNNEST($1::text[], $2::text[], $3::bigint[])",
        )
        .bind(&claim_kinds)
        .bind(&claim_refs)
        .bind(&claim_entry_ids)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    }

    // ── Postings — ordered so per-entry leg order survives, as hash_entry needs ──
    let posting_entry_ids: Vec<i64> = posting_batch_index
        .iter()
        .map(|&index| entry_ids[usize::try_from(index).unwrap_or_default()])
        .collect();
    sqlx::query(
        "INSERT INTO ledger_posting (entry_id, account_id, amount_minor, currency)
         SELECT e, a, m, c
         FROM UNNEST($1::bigint[], $2::bigint[], $3::bigint[], $4::text[])
              WITH ORDINALITY AS t(e, a, m, c, ordinality)
         ORDER BY ordinality",
    )
    .bind(&posting_entry_ids)
    .bind(&posting_accounts)
    .bind(&posting_amounts)
    .bind(&posting_currencies)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;

    Ok(BatchReport { posted, skipped })
}

/// Ensures an account exists, creating it if not.
///
/// # Errors
/// [`OneError::Upstream`] on a storage failure.
pub async fn ensure_account(
    tx: &mut PgConnection,
    key: &str,
    kind: &str,
    currency: &str,
) -> Result<i64> {
    // `ON CONFLICT DO NOTHING` + a plain SELECT, deliberately NOT `DO UPDATE ... RETURNING`.
    // The update form row-locks the existing account for the rest of the transaction, and the
    // shared accounts (`fees:ever:*`, `rail:funds`) then deadlock with the chain's advisory
    // lock: one writer holds the advisory lock (an earlier command in its batch already posted)
    // and wants the fee rows; another holds the fee rows from its own ensure and wants the
    // advisory lock. Found by the escrow tests running the suite concurrently.
    sqlx::query(
        "INSERT INTO ledger_account (key, kind, currency) VALUES ($1, $2, $3)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(key)
    .bind(kind)
    .bind(currency)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;
    sqlx::query("SELECT id FROM ledger_account WHERE key = $1")
        .bind(key)
        .fetch_one(&mut *tx)
        .await
        .map_err(upstream)?
        .try_get("id")
        .map_err(upstream)
}

/// The current balance of an account, in minor units.
///
/// # Errors
/// [`OneError::Upstream`] on a storage failure.
pub async fn balance(conn: &mut PgConnection, account: &str) -> Result<i64> {
    let total: Option<i64> = sqlx::query(
        "SELECT COALESCE(SUM(p.amount_minor), 0)::bigint AS total
         FROM ledger_posting p JOIN ledger_account a ON a.id = p.account_id
         WHERE a.key = $1",
    )
    .bind(account)
    .fetch_one(&mut *conn)
    .await
    .map_err(upstream)?
    .try_get("total")
    .map_err(upstream)?;
    Ok(total.unwrap_or(0))
}

/// What a verification run found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    /// Entries checked.
    pub entries: usize,
    /// The first entry whose recorded hash does not match its contents, if any.
    pub broken_at: Option<i64>,
    /// Whether every entry's postings still sum to zero.
    pub all_balanced: bool,
}

impl VerifyReport {
    /// Whether the ledger is intact.
    #[must_use]
    pub const fn is_intact(&self) -> bool {
        self.broken_at.is_none() && self.all_balanced
    }
}

/// Walks the whole ledger, recomputing every hash and re-checking every entry's balance.
///
/// This is the answer to "has anything been altered behind the application's back?" — the triggers
/// prevent alteration through the application, and this detects alteration around it. Intended to
/// run nightly and on demand via `ever-now-cli verify-ledger`.
///
/// # Errors
/// [`OneError::Upstream`] on a storage failure.
pub async fn verify(conn: &mut PgConnection) -> Result<VerifyReport> {
    let entries = sqlx::query(
        "SELECT id, ulid, kind, prev_hash, hash, platform_entity, rail, attestation_ref
         FROM ledger_entry ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(upstream)?;

    let mut expected_prev = String::new();
    let mut broken_at = None;
    let mut all_balanced = true;

    for row in &entries {
        let id: i64 = row.try_get("id").map_err(upstream)?;
        let ulid_text: String = row.try_get("ulid").map_err(upstream)?;
        let kind: String = row.try_get("kind").map_err(upstream)?;
        let prev_hash: String = row.try_get("prev_hash").map_err(upstream)?;
        let stored_hash: String = row.try_get("hash").map_err(upstream)?;
        let entity_key: String = row.try_get("platform_entity").map_err(upstream)?;
        let rail_key: Option<String> = row.try_get("rail").map_err(upstream)?;
        // Read as stored, re-hashed as stored: an entry written before this column existed reads
        // NULL and re-hashes through the branch that omits the field entirely, which is why the
        // whole history verifies unchanged. Unlike the entity and the rail there is nothing to
        // parse, so there is no unreadable case to fail on — it is an opaque reference by ruling.
        let attestation_ref: Option<String> = row.try_get("attestation_ref").map_err(upstream)?;

        let postings = sqlx::query(
            "SELECT a.key, p.amount_minor, p.currency
             FROM ledger_posting p JOIN ledger_account a ON a.id = p.account_id
             WHERE p.entry_id = $1 ORDER BY p.id",
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await
        .map_err(upstream)?;

        let mut sum: i64 = 0;
        let mut rebuilt = Vec::with_capacity(postings.len());
        let mut readable = true;
        for posting in &postings {
            let account: String = posting.try_get("key").map_err(upstream)?;
            let minor: i64 = posting.try_get("amount_minor").map_err(upstream)?;
            let code: String = posting.try_get("currency").map_err(upstream)?;
            sum = sum.saturating_add(minor);
            // A currency (or entity/rail) this build cannot parse is a row it cannot re-hash. That
            // is a broken entry, not a default — reading an unknown code as USD is exactly the
            // silent wrong number the stored currency code exists to prevent.
            let Ok(currency) = Currency::from_code(&code) else {
                readable = false;
                continue;
            };
            rebuilt.push(Posting {
                account,
                amount: Money::from_minor(minor, currency),
            });
        }
        if sum != 0 {
            all_balanced = false;
        }

        let (Ok(ulid), Ok(entity)) = (
            Ulid::from_string(&ulid_text),
            PlatformEntity::new(entity_key),
        ) else {
            broken_at.get_or_insert(id);
            continue;
        };
        let rail = if let Some(key) = rail_key {
            let Ok(rail) = Rail::new(key) else {
                broken_at.get_or_insert(id);
                continue;
            };
            Some(rail)
        } else {
            None
        };
        if !readable {
            broken_at.get_or_insert(id);
            continue;
        }
        let recomputed = hash_entry(
            &prev_hash,
            &ulid,
            &kind,
            &entity,
            rail.as_ref(),
            attestation_ref.as_deref(),
            &rebuilt,
        );

        // Two independent ways the chain can be wrong: this entry's contents no longer produce its
        // recorded hash, or its recorded predecessor is not the entry that actually precedes it.
        if recomputed != stored_hash || prev_hash != expected_prev {
            broken_at.get_or_insert(id);
        }
        expected_prev = stored_hash;
    }

    Ok(VerifyReport {
        entries: entries.len(),
        broken_at,
        all_balanced,
    })
}

fn upstream(error: impl core::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "postgres".to_owned(),
        message: error.to_string(),
    }
}

/// The entry kinds that make up "earned", and the whole of it.
///
/// An **allowlist**, and the choice is load-bearing. `ledger_entry.kind` is bare `TEXT` with no
/// `CHECK` and no enum, so nothing forces a reviewer to classify kind number eleven. Under a
/// blocklist that kind would be counted as earned *silently*, on a public append-only disclosure,
/// in the same direction as the defect this list exists to fix — and nobody files a bug saying
/// they were credited too much. Under an allowlist it is excluded until somebody names it, and
/// the failure is a seller reading a figure lower than their sales, who complains immediately.
///
/// It is a **family, not a sign**: the reversal is in the list beside its source, because the two
/// net. See [`credited_totals`] for why netting replaced the sign test outright.
pub const EARNED_ENTRY_KINDS: [&str; 2] = ["money.settled", "money.settle_reversed"];

/// Lifetime earned totals for a set of accounts — the boards' "earned" number.
///
/// Everything ever **settled to** the account for work sold, less any settlement later unwound.
/// An account's *balance* falls when money is paid out and "earned on Ever" must not, so
/// disbursements are not in [`EARNED_ENTRY_KINDS`] and never will be: a payout is not a
/// de-earning.
///
/// # 🔴 Why this is keyed on the KIND, not on the sign of the leg
///
/// A sum of every negative posting on the account, with no predicate on the entry at all, reasons
/// that a credit is money in and a debit is money out. That is true of a leg and false of an event.
///
/// `reverse_entry` is defined as *negate every leg*. `map_payout` posts a positive (debit) leg on
/// the seller, so its reversal posts a **negative** one — and a sign test reads that as earnings.
/// So a terminally refused payout, or a declined transfer, would raise the seller's public lifetime
/// earned figure by the refused amount: money no buyer ever paid, on the column the manifesto says
/// cannot be bought. `money.payout_reversed` does not say *the seller earned*; it says *the seller
/// never lost*.
///
/// The mirror would be wrong too, and a sign test cannot see that either: a reversed SALE would
/// leave its original credit standing, because the reversal's seller leg is positive. The kinds fix
/// both, which is why there is no sign test alongside them — the family nets itself, and `AND
/// amount_minor < 0` would silently preserve the second half.
///
/// # Two shapes here are deliberate
///
/// The kind predicate sits **inside** the `CASE`, not in the `WHERE`: an account whose only
/// postings are of other kinds still returns a row reading zero rather than vanishing, which is
/// the difference between "earned nothing" and "is not in this result".
///
/// Missing accounts do still not appear — an account that never earned has nothing to disclose,
/// and the caller renders the same "—" it would for zero.
///
/// # Errors
/// [`OneError::Upstream`] on a storage failure.
pub async fn credited_totals(
    conn: &mut PgConnection,
    keys: &[String],
) -> Result<Vec<(String, i64)>> {
    credited_totals_since(conn, keys, None).await
}

/// [`credited_totals`], counting only entries that occurred at or after `since` — `None` is every
/// entry, which is exactly [`credited_totals`].
///
/// The span is the entry's own `occurred_at`, the moment the credit was posted: for the immediate
/// lane that is the sale, for "paid after work" the release. That is "settled" as what a seller
/// EARNED in a span rather than what was bought from them in it.
///
/// # Errors
/// [`OneError::Upstream`] on storage failure.
pub async fn credited_totals_since(
    conn: &mut PgConnection,
    keys: &[String],
    since: Option<time::OffsetDateTime>,
) -> Result<Vec<(String, i64)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT a.key,
                SUM(CASE WHEN e.kind = ANY($2) THEN -p.amount_minor ELSE 0 END)::bigint
                    AS credited
         FROM ledger_posting p
         JOIN ledger_account a ON a.id = p.account_id
         JOIN ledger_entry   e ON e.id = p.entry_id
         WHERE a.key = ANY($1)
           AND ($3::timestamptz IS NULL OR e.occurred_at >= $3)
         GROUP BY a.key",
    )
    .bind(keys)
    .bind(&EARNED_ENTRY_KINDS[..])
    .bind(since)
    .fetch_all(&mut *conn)
    .await
    .map_err(upstream)?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("key").map_err(upstream)?,
                row.try_get("credited").map_err(upstream)?,
            ))
        })
        .collect()
}

/// One seller account's earned credit, split by the buyer who paid it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayerCredit {
    /// `seller:{handle}` — the caller's own key, echoed so a batched read demultiplexes.
    pub seller_key: String,
    /// The buyer as the LEDGER recorded them: the `payable:` suffix, which for an authed buyer is
    /// their account ULID — the same key space `linked_parties` matches on.
    ///
    /// `None` when the entry names no single payer. There is no such entry today; see the query.
    pub buyer: Option<String>,
    /// The posting currency, grouped rather than pooled — see the note in [`credited_by_payer`].
    pub currency: String,
    /// The credit, in minor units, positive.
    pub credited: i64,
}

/// [`credited_totals`], partitioned by the buyer who paid.
///
/// **The same total, split.** `SUM` over every row for one `seller_key` equals `credited_totals`
/// for that key, by construction — the same [`EARNED_ENTRY_KINDS`], the same accounts, the same
/// `-p.amount_minor`. That identity is the whole point: spec 019 FR-041 withholds board credit for
/// a linked sale, and a withholding is a PARTITION of a number the product must not change.
///
/// # Why the buyer comes from the sibling posting and not from a slot
///
/// `map_settle` debits `payable:{payer}` in the same entry that credits `seller:{handle}`, so the
/// payer is already in the ledger, under the ledger's own keys, with no new column and no new
/// write. The obvious alternative — joining `p_auction.slot.capture_ref` to the entry's reference —
/// is wrong four times over, and the first two are the ones that would not show up in a test:
///
/// 1. It is **dark on every seeded database and green in production, or the reverse**.
///    `apply_money` prepends the plugin id to the reference AFTER `map_settle` sets it, and the
///    seeder bypasses `apply_money` entirely — so a join written for one is blind to the other.
/// 2. `capture_ref` is **nullable and was never backfilled**, and a NULL there silently withholds
///    nothing — which is the one direction this rule must never fail in.
/// 3. There is no unique index on it, so a fan-out would double-count the withheld amount.
/// 4. `left(reference, n) = $1` is a function on the column and the reference index is a plain
///    btree, so it cannot be served at the thousand-seller page size the boards use.
///
/// The sibling posting has none of those properties: it is written by the same statement as the
/// credit, by every writer including the seeder, and it is reached through indexes that already
/// exist.
///
/// # Three things the SQL is careful about
///
/// **Grouped by ENTRY, never joined row to row.** `money.settled` posts FOUR legs — the payable,
/// the seller, and Ever's two fee accounts — so a plain sibling join would multiply the seller's
/// credit across them.
///
/// **`count(*) = 1`** makes an entry with two payable legs `None` — unattributed — rather than
/// attributing it to whichever posting happened to sort first. No such entry exists today;
/// `ledger_entry.kind` is bare `TEXT` with no `CHECK`, which is the reason [`EARNED_ENTRY_KINDS`]
/// is an allowlist, and this is that reasoning one level down.
///
/// **`substr(key, 9)`, not `split_part(key, ':', 2)`.** `payable:` is eight bytes and a guest
/// bidder's identifier is caller-supplied text that may itself contain a colon; `split_part` would
/// truncate it and mis-key the join it feeds.
///
/// **Currency is grouped, not assumed.** `credited_totals` may omit it only because a deferred
/// constraint pins an account to one currency. A read that adds a dimension states the guard it
/// relies on rather than inheriting it silently — the wallet does the same, explicitly.
///
/// # Errors
/// [`OneError::Upstream`] on a storage failure.
pub async fn credited_by_payer(
    conn: &mut PgConnection,
    keys: &[String],
) -> Result<Vec<PayerCredit>> {
    credited_by_payer_since(conn, keys, None).await
}

/// [`credited_by_payer`] over the entries that occurred at or after `since`; `None` is all of them.
/// The same span as [`credited_totals_since`], so a partition and the total it partitions always
/// describe one set of credits.
///
/// # Errors
/// [`OneError::Upstream`] on storage failure.
pub async fn credited_by_payer_since(
    conn: &mut PgConnection,
    keys: &[String],
    since: Option<time::OffsetDateTime>,
) -> Result<Vec<PayerCredit>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "WITH earned AS (
             SELECT p.entry_id,
                    a.key           AS seller_key,
                    p.currency      AS currency,
                    -p.amount_minor AS credited
               FROM ledger_posting p
               JOIN ledger_account a ON a.id = p.account_id
               JOIN ledger_entry   e ON e.id = p.entry_id
              WHERE a.key  = ANY($1)
                AND e.kind = ANY($2)
                AND ($3::timestamptz IS NULL OR e.occurred_at >= $3)
         ), payer AS (
             SELECT q.entry_id,
                    CASE WHEN count(*) = 1 THEN min(substr(pa.key, 9)) END AS buyer
               FROM ledger_posting q
               JOIN ledger_account pa ON pa.id = q.account_id
              WHERE q.entry_id IN (SELECT entry_id FROM earned)
                AND pa.key LIKE 'payable:%'
              GROUP BY q.entry_id
         )
         SELECT m.seller_key, m.currency, y.buyer, SUM(m.credited)::bigint AS credited
           FROM earned m
           LEFT JOIN payer y ON y.entry_id = m.entry_id
          GROUP BY m.seller_key, m.currency, y.buyer",
    )
    .bind(keys)
    .bind(&EARNED_ENTRY_KINDS[..])
    .bind(since)
    .fetch_all(&mut *conn)
    .await
    .map_err(upstream)?;
    rows.iter()
        .map(|row| {
            Ok(PayerCredit {
                seller_key: row.try_get("seller_key").map_err(upstream)?,
                buyer: row.try_get("buyer").map_err(upstream)?,
                currency: row.try_get("currency").map_err(upstream)?,
                credited: row.try_get("credited").map_err(upstream)?,
            })
        })
        .collect()
}

/// Every seller credited at or after `since` (`None`: ever), with that gross credit, largest first
/// and capped at `limit` — the candidates an earned section is drawn from.
///
/// Gross, not counted: the linkage partition is the composition root's (it needs the rail), so
/// this read only finds who COULD have earned a rank and the caller partitions the result. The
/// cap bounds that work; ties break by key so the cut is deterministic.
///
/// # Errors
/// [`OneError::Upstream`] on storage failure.
pub async fn credited_sellers_since(
    conn: &mut PgConnection,
    since: Option<time::OffsetDateTime>,
    limit: i64,
) -> Result<Vec<(String, i64)>> {
    let rows = sqlx::query(
        "SELECT a.key, SUM(-p.amount_minor)::bigint AS credited
           FROM ledger_posting p
           JOIN ledger_account a ON a.id = p.account_id
           JOIN ledger_entry   e ON e.id = p.entry_id
          WHERE a.key LIKE 'seller:%'
            AND e.kind = ANY($1)
            AND ($2::timestamptz IS NULL OR e.occurred_at >= $2)
          GROUP BY a.key
         HAVING SUM(-p.amount_minor) > 0
          ORDER BY credited DESC, a.key
          LIMIT $3",
    )
    .bind(&EARNED_ENTRY_KINDS[..])
    .bind(since)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(upstream)?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("key").map_err(upstream)?,
                row.try_get("credited").map_err(upstream)?,
            ))
        })
        .collect()
}

/// The ledger's migrations, applied with the core's (they share its namespace and keep the
/// `ledger_*` table names they have in Ever Now).
#[must_use]
pub const fn migration_set() -> ever_one_plugin_api::MigrationSet {
    ever_one_plugin_api::MigrationSet {
        schema: "core",
        migrations: MIGRATIONS,
    }
}

const MIGRATIONS: &[ever_one_plugin_api::Migration] = &[
    ever_one_plugin_api::Migration {
        version: 20_261_022_200_100,
        name: "ledger",
        sql: include_str!("../migrations/20261022200100_ledger.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_200_200,
        name: "ledger_idempotency",
        sql: include_str!("../migrations/20261022200200_ledger_idempotency.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_200_300,
        name: "ledger_entry_dimensions",
        sql: include_str!("../migrations/20261022200300_ledger_entry_dimensions.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_200_400,
        name: "ledger_read_paths",
        sql: include_str!("../migrations/20261022200400_ledger_read_paths.sql"),
    },
    ever_one_plugin_api::Migration {
        version: 20_261_022_200_500,
        name: "ledger_attestation_ref",
        sql: include_str!("../migrations/20261022200500_ledger_attestation_ref.sql"),
    },
];

#[cfg(test)]
mod tests {
    use crate::{PlatformEntity, Rail};
    use ever_one_core::{Currency, Money};

    use super::{NewEntry, Posting, hash_entry};

    const USD: Currency = Currency::Usd;

    fn money(minor: i64) -> Money {
        Money::from_minor(minor, USD)
    }

    fn entity() -> PlatformEntity {
        PlatformEntity::new("ever-technologies-ltd").unwrap()
    }

    /// The hashes on the books are lowercase hex of SHA-256, byte for byte as `sha2` 0.10 wrote
    /// them (0.11's digest does not format with `{:x}`): both values were computed outside this
    /// crate (Python's `hashlib`), so a change of encoding fails here before a row stops verifying.
    #[test]
    fn hashes_are_the_same_hex_as_before() {
        let ulid = ulid::Ulid::from_string("01JD3K5Z8E7Q4N2M6P9R1T3V5X").unwrap();
        let postings = [
            Posting::debit("rail:funds", money(10_000)),
            Posting::credit("seller:maria", money(10_000)).unwrap(),
        ];
        assert_eq!(
            hash_entry(
                "prev",
                &ulid,
                "bid.captured",
                &entity(),
                Some(&Rail::new("stripe").unwrap()),
                None,
                &postings
            ),
            "ac6ebe7f473ca1399dfc5ded4492d2b9c95ea5e24b88ba088f67f9cbb6102fd2"
        );
        assert_eq!(super::key_label("invoice-2026-0042"), "key#f408834de090");
    }

    #[test]
    fn a_balanced_entry_validates() {
        // A $100 capture: the rail holds it, the seller is owed 90, Ever's fees are 10.
        let entry = NewEntry::new(
            "bid.captured",
            entity(),
            vec![
                Posting::debit("rail:funds", money(10_000)),
                Posting::credit("seller:maria", money(9_000)).unwrap(),
                Posting::credit("fees:ever", money(1_000)).unwrap(),
            ],
        );
        entry.validate().expect("this entry balances");
    }

    #[test]
    fn an_unbalanced_entry_is_refused_with_the_shortfall_named() {
        let entry = NewEntry::new(
            "bid.captured",
            entity(),
            vec![
                Posting::debit("rail:funds", money(10_000)),
                Posting::credit("seller:maria", money(9_000)).unwrap(),
                // The fee leg is missing: 1,000 minor units unaccounted for.
            ],
        );
        let error = entry.validate().expect_err("must not balance");
        assert!(
            error.to_string().contains("does not balance"),
            "got {error}"
        );
    }

    #[test]
    fn an_empty_entry_is_refused() {
        assert!(
            NewEntry::new("nothing", entity(), vec![])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn the_hash_changes_when_anything_about_the_money_changes() {
        let ulid = ulid::Ulid::new();
        let ever = entity();
        let postings = vec![
            Posting::debit("rail:funds", money(10_000)),
            Posting::credit("seller:maria", money(10_000)).unwrap(),
        ];
        let base = hash_entry("", &ulid, "bid.captured", &ever, None, None, &postings);

        // The predecessor.
        assert_ne!(
            base,
            hash_entry("abc", &ulid, "bid.captured", &ever, None, None, &postings)
        );
        // The kind.
        assert_ne!(
            base,
            hash_entry("", &ulid, "bid.refunded", &ever, None, None, &postings)
        );
        // The merchant of record — the fact a tamperer would rewrite after the entity switch.
        let ever_inc = PlatformEntity::new("ever-inc").unwrap();
        assert_ne!(
            base,
            hash_entry("", &ulid, "bid.captured", &ever_inc, None, None, &postings)
        );
        // The rail.
        let stripe = Rail::new("stripe").unwrap();
        assert_ne!(
            base,
            hash_entry(
                "",
                &ulid,
                "bid.captured",
                &ever,
                Some(&stripe),
                None,
                &postings
            )
        );
        // An amount — the alteration that actually matters.
        let tampered = vec![
            Posting::debit("rail:funds", money(10_001)),
            Posting::credit("seller:maria", money(10_000)).unwrap(),
        ];
        assert_ne!(
            base,
            hash_entry("", &ulid, "bid.captured", &ever, None, None, &tampered)
        );
        // An account.
        let redirected = vec![
            Posting::debit("rail:funds", money(10_000)),
            Posting::credit("seller:someone-else", money(10_000)).unwrap(),
        ];
        assert_ne!(
            base,
            hash_entry("", &ulid, "bid.captured", &ever, None, None, &redirected)
        );
        // And it is stable for identical input, or nothing above means anything.
        assert_eq!(
            base,
            hash_entry("", &ulid, "bid.captured", &ever, None, None, &postings)
        );
    }

    /// The whole reason `attestation_ref` could be added to a hashed, append-only table.
    ///
    /// The pre-change algorithm is REIMPLEMENTED here rather than described, because the claim
    /// under test is about bytes: an entry that carries no attestation must hash to exactly what
    /// the algorithm that wrote every existing row would have produced for it. If someone later
    /// makes the field unconditional — the obvious `map_or("", ..)` shape used for the rail one
    /// line above it — every hash on the books stops matching its row and `verify` reports the
    /// ledger broken from entry 1. This test fails first instead.
    ///
    /// The second half is the control the first half needs: a hash that never moved would satisfy
    /// "absent hashes as before" by hashing nothing at all.
    #[test]
    fn an_absent_attestation_hashes_exactly_as_it_did_before_the_field_existed() {
        use sha2::{Digest as _, Sha256};

        let ulid = ulid::Ulid::new();
        let ever = entity();
        let stripe = Rail::new("stripe").unwrap();
        let postings = vec![
            Posting::debit("rail:funds", money(10_000)),
            Posting::credit("seller:maria", money(10_000)).unwrap(),
        ];

        // Verbatim the algorithm without the attestation field.
        let legacy = {
            let mut hasher = Sha256::new();
            hasher.update(b"");
            hasher.update(b"\x1f");
            hasher.update(ulid.to_string().as_bytes());
            hasher.update(b"\x1f");
            hasher.update(b"bid.captured");
            hasher.update(b"\x1f");
            hasher.update(ever.as_str().as_bytes());
            hasher.update(b"\x1f");
            hasher.update(stripe.as_str().as_bytes());
            for posting in &postings {
                hasher.update(b"\x1e");
                hasher.update(posting.account.as_bytes());
                hasher.update(b"\x1f");
                hasher.update(posting.amount.minor().to_le_bytes());
                hasher.update(b"\x1f");
                hasher.update(posting.amount.currency().code().as_bytes());
            }
            hex::encode(hasher.finalize())
        };

        assert_eq!(
            legacy,
            hash_entry(
                "",
                &ulid,
                "bid.captured",
                &ever,
                Some(&stripe),
                None,
                &postings
            ),
            "an absent attestation must hash exactly as it did before the field existed, or every row already on the books stops verifying"
        );

        // The control: the field is genuinely hashed when it is there.
        assert_ne!(
            legacy,
            hash_entry(
                "",
                &ulid,
                "bid.captured",
                &ever,
                Some(&stripe),
                Some("attestation:01J9"),
                &postings
            ),
            "a present attestation must change the hash, or the field is committed to nothing"
        );
    }

    /// `None` and `Some("")` would hash differently while reading identically to a human, so the
    /// blank is refused rather than normalised into absence. The control is the absent case: a
    /// validator that refused every attestation would satisfy the first assertion alone.
    #[test]
    fn a_blank_attestation_is_refused_and_an_absent_one_is_not() {
        let postings = || {
            vec![
                Posting::debit("rail:funds", money(10_000)),
                Posting::credit("seller:maria", money(10_000)).unwrap(),
            ]
        };
        let blank = NewEntry::new("bid.captured", entity(), postings()).with_attestation("   ");
        let error = blank
            .validate()
            .expect_err("a blank attestation is refused");
        assert!(
            error.to_string().contains("attestation_ref"),
            "the message must name the field: got {error}"
        );

        NewEntry::new("bid.captured", entity(), postings())
            .validate()
            .expect("an entry with no attestation at all is ordinary and still valid");
        NewEntry::new("bid.captured", entity(), postings())
            .with_attestation("attestation:01J9")
            .validate()
            .expect("a real attestation reference is accepted");
    }

    /// Field separators exist so that moving a character between adjacent fields cannot produce
    /// the same hash. Without them `("ab", "c")` and `("a", "bc")` would collide.
    #[test]
    fn adjacent_fields_cannot_be_confused() {
        let ulid = ulid::Ulid::new();
        let ever = entity();
        let a = hash_entry(
            "",
            &ulid,
            "x",
            &ever,
            None,
            None,
            &[Posting::debit("ab", money(0))],
        );
        let b = hash_entry(
            "",
            &ulid,
            "x",
            &ever,
            None,
            None,
            &[Posting::debit("a", money(0))],
        );
        assert_ne!(a, b);
    }
}
