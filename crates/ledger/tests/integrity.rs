//! Ledger integrity, against real Postgres.
//!
//! Every test here attacks the ledger the way a bug or an intruder would, and asserts the
//! **database** stops it. Testing that the Rust code refuses an unbalanced entry proves only that
//! this code path refuses it; the guarantee has to hold for the next code path too, and for
//! `psql`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions in tests are the point; the skip notice must reach the operator"
)]

use ever_one_core::{Currency, Money};
use ever_one_db::{apply, connect, core_migration_set};
use ever_one_ledger::{NewEntry, PlatformEntity, Posting, balance, ensure_account, post, verify};
use sqlx::{Acquire, PgPool};

const USD: Currency = Currency::Usd;

fn money(minor: i64) -> Money {
    Money::from_minor(minor, USD)
}

/// The default merchant of record; tests that need a different one construct their own.
fn entity() -> PlatformEntity {
    PlatformEntity::new("ever-technologies-ltd").unwrap()
}

/// Serialises this file.
///
/// The hash chain is global: one tampered entry invalidates verification for every entry after it,
/// so the tampering test needs the chain to itself. Relying on `--test-threads=1` would make
/// correctness depend on a flag someone remembers to pass. These tests take about a second in
/// total, so serialising them costs nothing and cannot be forgotten.
static LEDGER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        assert!(
            std::env::var("EVER_ALLOW_NO_DB").is_ok(),
            "DATABASE_URL is not set, and EVER_ALLOW_NO_DB is not either — silently skipping the ledger's integrity tests \
             would make a green run meaningless for the one part of the system that moves money"
        );
        eprintln!("SKIPPED: DATABASE_URL is not set — these tests require real Postgres");
        return None;
    };
    let pool = connect(&url, 8)
        .await
        .expect("DATABASE_URL is set but unreachable");
    apply(&pool, &core_migration_set())
        .await
        .expect("core migrations");
    apply(&pool, &ever_one_ledger::migration_set())
        .await
        .expect("ledger migrations");
    Some(pool)
}

/// Unique account keys per test, so tests do not interfere.
fn keys(prefix: &str) -> (String, String, String) {
    // A clock alone is not unique. Tests in one binary run CONCURRENTLY, so two calls can read the
    // same nanosecond — and then two ids a test believes are distinct are one id, the second insert
    // fails on a key it believed was fresh, and the failure reads as a product defect. That is how
    // `reading_a_checkout_requires_its_own_token` can fail.
    //
    // 🔴 The counter is a SEPARATE FIELD, not added to the clock. Adding it looked right and is
    // not: a sum is one number two different pairs can reach — a call at tick T with counter 5
    // and a call at tick T+2 with counter 3 render the same string. CI caught it at 2 in 2000,
    // on the very test written to prove this could not happen.
    //
    // Rendered side by side the pair is injective, because the counter alone already is: every
    // caller gets its own value from one atomic. The clock is what keeps ids fresh across RUNS;
    // the counter is what keeps them distinct within one.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (
        format!("gateway:{prefix}:{nanos}-{seq}"),
        format!("seller:{prefix}:{nanos}-{seq}"),
        format!("fees:{prefix}:{nanos}-{seq}"),
    )
}

/// A reference unique to this run.
///
/// `post()` treats `(kind, reference)` as an idempotency key, so a FIXED literal reference in a
/// test that runs twice against the same database is a replay — and on the second run `post`
/// correctly returns the original instead of writing new postings. These tests already
/// parameterise their ACCOUNT keys by nanos for the same reason; references need it too.
///
/// This is not a workaround for the idempotency rule. It is the test saying what it actually
/// means: "a new action", not "the same action again".
fn unique_ref(label: &str) -> String {
    // A clock alone is not unique. Tests in one binary run CONCURRENTLY, so two calls can read the
    // same nanosecond — and then two ids a test believes are distinct are one id, the second insert
    // fails on a key it believed was fresh, and the failure reads as a product defect. That is how
    // `reading_a_checkout_requires_its_own_token` can fail.
    //
    // 🔴 The counter is a SEPARATE FIELD, not added to the clock. Adding it looked right and is
    // not: a sum is one number two different pairs can reach — a call at tick T with counter 5
    // and a call at tick T+2 with counter 3 render the same string. CI caught it at 2 in 2000,
    // on the very test written to prove this could not happen.
    //
    // Rendered side by side the pair is injective, because the counter alone already is: every
    // caller gets its own value from one atomic. The clock is what keeps ids fresh across RUNS;
    // the counter is what keeps them distinct within one.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{label}:{nanos}-{seq}")
}

/// The platform's fee split, posted as it will really be posted.
#[tokio::test]
async fn a_hundred_dollar_capture_splits_and_balances() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, fees) = keys("capture");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &fees, "revenue", "USD")
        .await
        .expect("account");

    // Buyer paid $110 (bid + 10%); the seller is owed $90 (bid − 10%); Ever's gross is $20.
    post(
        &mut tx,
        &NewEntry::new(
            "bid.captured",
            entity(),
            vec![
                Posting::debit(&gateway, money(11_000)),
                Posting::credit(&seller, money(9_000)).unwrap(),
                Posting::credit(&fees, money(2_000)).unwrap(),
            ],
        )
        .with_reference(unique_ref("auction:test")),
    )
    .await
    .expect("the entry balances");
    tx.commit().await.expect("commit");

    assert_eq!(balance(&mut conn, &gateway).await.unwrap(), 11_000);
    assert_eq!(
        balance(&mut conn, &seller).await.unwrap(),
        -9_000,
        "a liability is a credit"
    );
    assert_eq!(balance(&mut conn, &fees).await.unwrap(), -2_000);
}

/// The database must refuse an unbalanced entry even when the application does not check.
///
/// This bypasses `post()` entirely and writes the rows directly, because that is exactly what a
/// future code path — or a migration script, or a person with `psql` — would do.
#[tokio::test]
async fn the_database_refuses_an_unbalanced_entry_written_directly() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, _) = keys("unbalanced");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    let gateway_id = ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    let seller_id = ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");

    let entry_id: i64 = sqlx::query(
        "INSERT INTO ledger_entry (ulid, kind, prev_hash, hash, platform_entity)
         VALUES ($1, 'hand.written', '', 'nonsense', 'ever-technologies-ltd') RETURNING id",
    )
    .bind(ulid::Ulid::new().to_string())
    .fetch_one(&mut *tx)
    .await
    .expect("entry")
    .get::<i64, _>(0);

    for (account_id, amount) in [(gateway_id, 10_000_i64), (seller_id, -9_000_i64)] {
        sqlx::query(
            "INSERT INTO ledger_posting (entry_id, account_id, amount_minor, currency)
             VALUES ($1, $2, $3, 'USD')",
        )
        .bind(entry_id)
        .bind(account_id)
        .bind(amount)
        .execute(&mut *tx)
        .await
        .expect("postings insert; the check is deferred to commit");
    }

    // 1,000 minor units unaccounted for. The deferred trigger fires here, not at insert.
    let error = tx.commit().await.expect_err("commit must fail");
    let text = error.to_string();
    assert!(
        text.contains("does not balance"),
        "the database must refuse it and say why; got: {text}"
    );
}

/// Append-only, enforced by the database rather than by convention.
#[tokio::test]
async fn entries_and_postings_cannot_be_updated_or_deleted() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, _) = keys("immutable");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    let record = post(
        &mut tx,
        &NewEntry::new(
            "bid.captured",
            entity(),
            vec![
                Posting::debit(&gateway, money(5_000)),
                Posting::credit(&seller, money(5_000)).unwrap(),
            ],
        ),
    )
    .await
    .expect("post");
    tx.commit().await.expect("commit");

    // The attack: quietly change an amount.
    let update = sqlx::query("UPDATE ledger_posting SET amount_minor = 1 WHERE entry_id = $1")
        .bind(record.id)
        .execute(&mut *conn)
        .await;
    assert!(update.is_err(), "an UPDATE on a posting must be refused");
    assert!(
        update.unwrap_err().to_string().contains("append-only"),
        "and it must say why, so the next person does not try again"
    );

    // The other attack: make an entry disappear.
    let delete = sqlx::query("DELETE FROM ledger_entry WHERE id = $1")
        .bind(record.id)
        .execute(&mut *conn)
        .await;
    assert!(delete.is_err(), "a DELETE on an entry must be refused");

    // And the money is still where it was.
    assert_eq!(balance(&mut conn, &gateway).await.unwrap(), 5_000);
}

/// A correction is a reversal, not an edit — and both entries survive, which is the point.
#[tokio::test]
async fn a_mistake_is_corrected_by_reversing_it() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, _) = keys("reversal");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");

    post(
        &mut tx,
        &NewEntry::new(
            "bid.captured",
            entity(),
            vec![
                Posting::debit(&gateway, money(7_000)),
                Posting::credit(&seller, money(7_000)).unwrap(),
            ],
        ),
    )
    .await
    .expect("the original");

    post(
        &mut tx,
        &NewEntry::new(
            "bid.captured.reversed",
            entity(),
            vec![
                Posting::credit(&gateway, money(7_000)).unwrap(),
                Posting::debit(&seller, money(7_000)),
            ],
        )
        .with_reference(unique_ref("correcting the entry above")),
    )
    .await
    .expect("the reversal");
    tx.commit().await.expect("commit");

    assert_eq!(
        balance(&mut conn, &gateway).await.unwrap(),
        0,
        "the money is back"
    );

    let entries: i64 = sqlx::query("SELECT COUNT(*)::bigint FROM ledger_entry")
        .fetch_one(&mut *conn)
        .await
        .expect("count")
        .get(0);
    assert!(
        entries >= 2,
        "both the mistake and its correction remain in the history"
    );
}

/// The chain verifies, and — the part that matters — it stops verifying if history is altered
/// around the application. Without the second half, "verify passed" would mean nothing.
#[tokio::test]
async fn verification_detects_tampering() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, _) = keys("tamper");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    let record = post(
        &mut tx,
        &NewEntry::new(
            "bid.captured",
            entity(),
            vec![
                Posting::debit(&gateway, money(3_000)),
                Posting::credit(&seller, money(3_000)).unwrap(),
            ],
        ),
    )
    .await
    .expect("post");
    tx.commit().await.expect("commit");

    let before = verify(&mut conn).await.expect("verify");
    assert!(
        before.is_intact(),
        "an untouched ledger must verify: {before:?}"
    );
    assert!(before.entries > 0);

    // Tamper the way only a database superuser could: disable the trigger, change an amount, put
    // the trigger back. This is the scenario the hash chain exists for — the triggers prevent
    // alteration through the application; the chain detects alteration around it.
    sqlx::query("ALTER TABLE ledger_posting DISABLE TRIGGER ledger_posting_immutable")
        .execute(&mut *conn)
        .await
        .expect("disable trigger");
    // Exactly ONE leg — the debit. Updating both would be a different (and less realistic)
    // alteration, and it makes the restore below ambiguous: my first version of this test did
    // that, set both legs to the same value, and left the entry out of balance by 6,000.
    sqlx::query(
        "UPDATE ledger_posting SET amount_minor = 999 WHERE entry_id = $1 AND amount_minor = 3000",
    )
    .bind(record.id)
    .execute(&mut *conn)
    .await
    .expect("tamper");
    sqlx::query("ALTER TABLE ledger_posting ENABLE TRIGGER ledger_posting_immutable")
        .execute(&mut *conn)
        .await
        .expect("re-enable trigger");

    let after = verify(&mut conn).await.expect("verify");

    // Put it back BEFORE asserting, so a failing assertion does not leave the shared ledger
    // permanently broken. A verify-ledger that always fails is worse than one that never runs:
    // the alert is already red, so the next real breakage arrives into noise.
    sqlx::query("ALTER TABLE ledger_posting DISABLE TRIGGER ledger_posting_immutable")
        .execute(&mut *conn)
        .await
        .expect("disable trigger");
    sqlx::query(
        "UPDATE ledger_posting SET amount_minor = 3000 WHERE entry_id = $1 AND amount_minor = 999",
    )
    .bind(record.id)
    .execute(&mut *conn)
    .await
    .expect("restore");
    sqlx::query("ALTER TABLE ledger_posting ENABLE TRIGGER ledger_posting_immutable")
        .execute(&mut *conn)
        .await
        .expect("re-enable trigger");

    assert!(
        !after.is_intact(),
        "verification must NOT pass over altered history"
    );
    assert!(
        after.broken_at.is_some() || !after.all_balanced,
        "and it must say where: {after:?}"
    );

    // And the restoration really restored it, or the cleanup above is a comforting no-op.
    let restored = verify(&mut conn).await.expect("verify");
    assert!(
        restored.is_intact(),
        "the test must leave the ledger verifiable: {restored:?}"
    );
}

use sqlx::Row as _;

/// 🔴 **A replayed money command must not post a second entry.**
///
/// Every `MoneyCommand` carries an `idempotency_key`, `plugin-host::apply` threads it into
/// `reference`, and the doc comments promise retries are safe. Until migration 20260830120000
/// nothing enforced that: `ledger_entry.ulid` is UNIQUE but `post` mints a fresh one per call, so
/// the constraint could never fire on a replay, and `reference` had only a plain index.
///
/// What made it dangerous is what this test deliberately also asserts: **the duplicate balanced.**
/// Same four legs summing to zero, valid hash link, every deferred trigger satisfied. A system that
/// checks only balance cannot see a double-booked fee, which is why this needs its own test rather
/// than trusting the invariants that already exist.
#[tokio::test]
async fn replaying_the_same_entry_returns_the_original_and_posts_nothing_new() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, fees) = keys("idem");
    // Unique per run, then REPLAYED within the run. A fixed literal would be replayed across runs
    // too — which the idempotency this test is proving would correctly absorb, leaving the test
    // asserting against an entry written by an earlier run with different accounts.
    let reference = unique_ref("capture");

    let build = || {
        NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(&gateway, Money::from_minor(10_500, Currency::Usd)),
                Posting::credit(&seller, Money::from_minor(9_000, Currency::Usd)).unwrap(),
                Posting::credit(&fees, Money::from_minor(1_500, Currency::Usd)).unwrap(),
            ],
        )
        .with_reference(reference.clone())
    };

    let mut tx = pool.begin().await.unwrap();
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .unwrap();
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .unwrap();
    ensure_account(&mut tx, &fees, "revenue", "USD")
        .await
        .unwrap();
    let first = post(&mut tx, &build()).await.unwrap();
    tx.commit().await.unwrap();

    // The retry: same command, same key, a separate transaction — exactly how a redelivered job or
    // a client retry arrives.
    let mut tx = pool.begin().await.unwrap();
    let second = post(&mut tx, &build()).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(
        first, second,
        "a replay must return the ORIGINAL entry, not a new one"
    );

    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_entry WHERE kind = 'money.settled' AND reference = $1",
    )
    .bind(&reference)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1, "the replay must not have written a second entry");

    // And the money is booked once. This is the assertion that would have failed before the fix,
    // while every balance check still passed.
    let seller_total: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(p.amount_minor), 0)::bigint FROM ledger_posting p
         JOIN ledger_account a ON a.id = p.account_id WHERE a.key = $1",
    )
    .bind(&seller)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        seller_total, -9_000,
        "the seller must be credited exactly once, not twice"
    );
}

/// The control for the test above: a DIFFERENT idempotency key is a different action, and must
/// still post. Without this, the idempotency test would also pass if `post` had simply stopped
/// writing anything at all.
///
/// The references are per-run, for the reason [`unique_ref`] gives. With the literals `capture-one`
/// / `capture-two` and only the accounts carrying the nanos, the test would pass on entries it had
/// not written: from the second run onward `post` would correctly replay the FIRST run's two
/// entries — booked against that run's accounts — and `assert_ne!` would be satisfied by two
/// strangers. The balance assertion below is what makes the difference visible rather than a matter
/// of trust: it counts money on accounts only this run can have touched.
#[tokio::test]
async fn a_different_idempotency_key_still_posts_a_new_entry() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, fees) = keys("idem-ctl");
    let (one, two) = (unique_ref("capture-one"), unique_ref("capture-two"));

    let build = |key: &str| {
        NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(&gateway, Money::from_minor(10_500, Currency::Usd)),
                Posting::credit(&seller, Money::from_minor(9_000, Currency::Usd)).unwrap(),
                Posting::credit(&fees, Money::from_minor(1_500, Currency::Usd)).unwrap(),
            ],
        )
        .with_reference(key.to_owned())
    };

    let mut tx = pool.begin().await.unwrap();
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .unwrap();
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .unwrap();
    ensure_account(&mut tx, &fees, "revenue", "USD")
        .await
        .unwrap();
    let first = post(&mut tx, &build(&one)).await.unwrap();
    let second = post(&mut tx, &build(&two)).await.unwrap();
    tx.commit().await.unwrap();

    assert_ne!(
        first, second,
        "two genuinely different actions must produce two entries"
    );

    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        balance(&mut conn, &seller).await.unwrap(),
        -18_000,
        "and both must have booked HERE — two credits of 9,000 on an account this run created, \
         not two entries handed back from an earlier one"
    );
}

/// 🔴 **The same reference is not the same request.**
///
/// `(kind, reference)` says two calls claim one idempotency key. It never says they are the same
/// *action*. A `post` that assumed so would hand the second caller the first's entry, never post
/// its own money, and report success. Two plugins minting a reference out of one caller key would
/// hit exactly that — a rank claim that charges nobody while the board says it is paid.
///
/// So a claimed reference whose entry moved DIFFERENT money is refused. The control is
/// `replaying_the_same_entry_returns_the_original_and_posts_nothing_new` above: identical money
/// under one reference is still absorbed in silence, because that one really is a retry.
#[tokio::test]
async fn a_reference_claimed_by_different_money_is_refused_not_replayed() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, fees) = keys("collision");
    let reference = unique_ref("capture");

    let mut tx = pool.begin().await.unwrap();
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .unwrap();
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .unwrap();
    ensure_account(&mut tx, &fees, "revenue", "USD")
        .await
        .unwrap();
    post(
        &mut tx,
        &NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(&gateway, money(10_500)),
                Posting::credit(&seller, money(9_000)).unwrap(),
                Posting::credit(&fees, money(1_500)).unwrap(),
            ],
        )
        .with_reference(reference.clone()),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // A different sale that happens to have minted the same reference: a $21 movement, not the
    // $105 one already on the books.
    let mut tx = pool.begin().await.unwrap();
    let error = post(
        &mut tx,
        &NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(&gateway, money(2_100)),
                Posting::credit(&seller, money(1_800)).unwrap(),
                Posting::credit(&fees, money(300)).unwrap(),
            ],
        )
        .with_reference(reference.clone()),
    )
    .await
    .expect_err("a reference that booked different money must not be answered with that entry");
    tx.rollback().await.unwrap();

    // The refusal must identify the collision WITHOUT quoting the reference. Every reference is
    // built around the caller's idempotency key, and this message reaches a stranger verbatim
    // through the API's 409 — so the operator gets a stable label instead: the same collision
    // always renders the same way and two reports can be matched, while the key itself stays the
    // caller's. The raw reference is asserted ABSENT for that reason, and the label present so the
    // absence is not satisfied by a message that identifies nothing at all.
    let text = error.to_string();
    assert!(
        !text.contains(&reference),
        "the refusal echoes the caller's reference, which carries their idempotency key: {error}"
    );
    assert!(
        text.contains(&ever_one_ledger::key_label(&reference)),
        "the refusal must still name the collision by its stable label: {error}"
    );

    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        balance(&mut conn, &seller).await.unwrap(),
        -9_000,
        "only the first sale is on the books — the refusal must neither book the second nor hand \
         its caller the first as though it already had"
    );
}

/// An account has a currency, and a posting into it must match. Mixing is a rejected write, never a
/// converted one.
///
/// Written directly rather than through `post()`, because the Rust validator only guards this
/// code path; the trigger has to stop `psql` too. The matching-currency control is every other
/// test in this file — all of them post USD into USD accounts and commit.
#[tokio::test]
async fn a_posting_whose_currency_disagrees_with_its_account_is_rejected() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, _, _) = keys("currency-mismatch");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    // The account is denominated in EUR — created directly, since the Rust Currency enum
    // deliberately cannot express it yet. The schema is multi-currency from the first migration;
    // the enum grows when settlement does.
    let account_id = ensure_account(&mut tx, &gateway, "asset", "EUR")
        .await
        .expect("account");
    let entry_id: i64 = sqlx::query(
        "INSERT INTO ledger_entry (ulid, kind, prev_hash, hash, platform_entity)
         VALUES ($1, 'hand.written', '', 'nonsense', 'ever-technologies-ltd') RETURNING id",
    )
    .bind(ulid::Ulid::new().to_string())
    .fetch_one(&mut *tx)
    .await
    .expect("entry")
    .get::<i64, _>(0);

    let error = sqlx::query(
        "INSERT INTO ledger_posting (entry_id, account_id, amount_minor, currency)
         VALUES ($1, $2, 100, 'USD')",
    )
    .bind(entry_id)
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .expect_err("a USD posting into a EUR account must be refused at insert");
    let text = error.to_string();
    assert!(
        text.contains("rejected write"),
        "the refusal must cite the rule; got: {text}"
    );
}

/// Doc 32: an entry that moves money at the rail must say which rail moved it.
///
/// Both halves in one test — the refusal without a rail, then the same shape with a rail as the
/// control that proves the guard is not refusing everything.
#[tokio::test]
async fn an_entry_posting_to_rail_funds_must_name_its_rail() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (_, seller, _) = keys("rail-required");

    let mut conn = pool.acquire().await.expect("connection");

    // Without a rail: refused at commit (the check is deferred — only the postings reveal that
    // rail:funds is touched).
    let mut tx = conn.begin().await.expect("begin");
    let rail_id = ensure_account(&mut tx, "rail:funds", "asset", "USD")
        .await
        .expect("account");
    let seller_id = ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    let entry_id: i64 = sqlx::query(
        "INSERT INTO ledger_entry (ulid, kind, prev_hash, hash, platform_entity)
         VALUES ($1, 'hand.written', '', 'nonsense', 'ever-technologies-ltd') RETURNING id",
    )
    .bind(ulid::Ulid::new().to_string())
    .fetch_one(&mut *tx)
    .await
    .expect("entry")
    .get::<i64, _>(0);
    for (account_id, amount) in [(rail_id, 5_000_i64), (seller_id, -5_000_i64)] {
        sqlx::query(
            "INSERT INTO ledger_posting (entry_id, account_id, amount_minor, currency)
             VALUES ($1, $2, $3, 'USD')",
        )
        .bind(entry_id)
        .bind(account_id)
        .bind(amount)
        .execute(&mut *tx)
        .await
        .expect("postings insert; the check is deferred to commit");
    }
    let error = tx
        .commit()
        .await
        .expect_err("commit must fail without a rail");
    assert!(
        error.to_string().contains("without naming its rail"),
        "got: {error}"
    );

    // The control: the identical movement through `post()` with `via_rail` commits.
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, "rail:funds", "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    post(
        &mut tx,
        &NewEntry::new(
            "money.captured",
            entity(),
            vec![
                Posting::debit("rail:funds", money(5_000)),
                Posting::credit(&seller, money(5_000)).unwrap(),
            ],
        )
        .via_rail(ever_one_ledger::Rail::new("stripe").unwrap())
        .with_reference(unique_ref("rail-control")),
    )
    .await
    .expect("the same movement with a named rail must post");
    tx.commit().await.expect("commit");
}

/// Every money row records the entity that was merchant of record at the time — a stored value the
/// writer supplies, never a database default a writer could forget into.
#[tokio::test]
async fn the_platform_entity_is_stored_and_has_no_default() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, _) = keys("entity");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    let record = post(
        &mut tx,
        &NewEntry::new(
            "bid.captured",
            PlatformEntity::new("ever-inc").unwrap(),
            vec![
                Posting::debit(&gateway, money(700)),
                Posting::credit(&seller, money(700)).unwrap(),
            ],
        )
        .with_reference(unique_ref("entity-stored")),
    )
    .await
    .expect("post");
    tx.commit().await.expect("commit");

    let stored: String = sqlx::query("SELECT platform_entity FROM ledger_entry WHERE id = $1")
        .bind(record.id)
        .fetch_one(&mut *conn)
        .await
        .expect("row")
        .get(0);
    assert_eq!(
        stored, "ever-inc",
        "the entity on the row must be the one the writer named, not the launch default"
    );

    // A writer that forgets the entity fails loudly — the backfill DEFAULT was dropped.
    let mut tx = conn.begin().await.expect("begin");
    let error = sqlx::query(
        "INSERT INTO ledger_entry (ulid, kind, prev_hash, hash)
         VALUES ($1, 'hand.written', '', 'nonsense')",
    )
    .bind(ulid::Ulid::new().to_string())
    .execute(&mut *tx)
    .await
    .expect_err("an entry without an entity must be refused");
    assert!(
        error.to_string().contains("platform_entity"),
        "got: {error}"
    );
}

/// Concurrent writers must extend the chain, never fork it.
///
/// The original tail lock (`ORDER BY id DESC LIMIT 1 FOR UPDATE`) passed every serial test and
/// forked under the first genuinely concurrent caller: the blocked writer resumed against the
/// OLD tail — the new entry being invisible to its snapshot — and two entries then shared one
/// `prev_hash`. This is the regression test for that: eight concurrent posts, then a full
/// verification walk, which is exactly the check that caught it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_posts_extend_the_chain_without_forking() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };

    let mut writers = Vec::new();
    for index in 0..8 {
        let pool = pool.clone();
        writers.push(tokio::spawn(async move {
            let (gateway, seller, _) = keys(&format!("fork{index}"));
            let mut conn = pool.acquire().await.expect("connection");
            let mut tx = conn.begin().await.expect("begin");
            ensure_account(&mut tx, &gateway, "asset", "USD")
                .await
                .expect("account");
            ensure_account(&mut tx, &seller, "liability", "USD")
                .await
                .expect("account");
            post(
                &mut tx,
                &NewEntry::new(
                    "bid.captured",
                    entity(),
                    vec![
                        Posting::debit(&gateway, money(1_000 + index)),
                        Posting::credit(&seller, money(1_000 + index)).unwrap(),
                    ],
                )
                .with_reference(unique_ref(&format!("fork{index}"))),
            )
            .await
            .expect("post");
            tx.commit().await.expect("commit");
        }));
    }
    for writer in writers {
        writer.await.expect("writer task");
    }

    let mut conn = pool.acquire().await.expect("connection");
    let report = verify(&mut conn).await.expect("verify");
    assert!(
        report.is_intact(),
        "eight concurrent writers forked or broke the chain: {report:?}"
    );
}

/// `credited_totals` reports what was ever settled TO an account, unmoved by later debits —
/// the boards' "earned" number must not fall when a seller is paid out.
///
/// This is the half the kind allowlist must NOT break, which is why it stays exactly as written:
/// a disbursement is not a de-earning. Its sibling
/// `a_reversed_transfer_is_not_an_earning_and_a_reversed_sale_is_not_still_earned` holds the other
/// half — the retraction of a disbursement is not an earning either.
#[tokio::test]
async fn credited_totals_ignore_debits_and_missing_accounts() {
    let Some(pool) = pool().await else { return };
    let seller = format!("seller:{}", unique_ref("earned"));
    let gateway = format!("gateway:{}", unique_ref("earned"));

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    // Settled $90 to the seller…
    post(
        &mut tx,
        &NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(&gateway, money(9_000)),
                Posting::credit(&seller, money(9_000)).unwrap(),
            ],
        )
        .with_reference(unique_ref("earn")),
    )
    .await
    .expect("settle");
    // …then paid $60 of it out. The BALANCE drops; what was earned does not.
    post(
        &mut tx,
        &NewEntry::new(
            "money.paid_out",
            entity(),
            vec![
                Posting::debit(&seller, money(6_000)),
                Posting::credit(&gateway, money(6_000)).unwrap(),
            ],
        )
        .with_reference(unique_ref("payout")),
    )
    .await
    .expect("payout");
    tx.commit().await.expect("commit");

    let totals = ever_one_ledger::credited_totals(
        &mut conn,
        &[seller.clone(), "seller:never-existed-xyz".to_owned()],
    )
    .await
    .expect("credited_totals");
    assert_eq!(
        totals,
        vec![(seller.clone(), 9_000)],
        "credits only; the missing account is simply absent"
    );
    assert_eq!(
        balance(&mut conn, &seller).await.unwrap(),
        -3_000,
        "the balance DID fall — which is exactly why earned must not read it"
    );
}

/// The `attestation_ref` field, against the real column and the real chain.
///
/// The unit test beside `hash_entry` proves the ALGORITHM leaves an absent attestation out of the
/// hash. This proves the consequence that actually matters: a ledger whose history mixes entries
/// written without the field and entries written with it still verifies end to end, because the
/// absent ones hash the way they always did. A mixed history is the only interesting case — a
/// chain of entries that all carry the field would verify even if the `None` branch were broken,
/// and so would a chain where none do.
#[tokio::test]
async fn a_history_mixing_attested_and_unattested_entries_still_verifies() {
    let _guard = LEDGER.lock().await;
    let Some(pool) = pool().await else { return };
    let (gateway, seller, _) = keys("attestation");

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");

    let legs = |minor: i64| {
        vec![
            Posting::debit(&gateway, money(minor)),
            Posting::credit(&seller, money(minor)).unwrap(),
        ]
    };

    // Written the way every entry in Ever is written today: no attestation at all.
    let plain = post(
        &mut tx,
        &NewEntry::new("bid.captured", entity(), legs(1_100)),
    )
    .await
    .expect("post an entry with no attestation");
    // And one carrying the reference an autonomous settlement will one day attach.
    let attested = post(
        &mut tx,
        &NewEntry::new("bid.captured", entity(), legs(1_200))
            .with_attestation("attestation:01J9ZZ-meter-heartbeat"),
    )
    .await
    .expect("post an entry carrying an attestation");
    // Then an unattested one AFTER the attested one, so the absent case has to re-hash correctly
    // in the middle of a chain and not only at the end of it.
    post(
        &mut tx,
        &NewEntry::new("bid.captured", entity(), legs(1_300)),
    )
    .await
    .expect("post a second entry with no attestation");
    tx.commit().await.expect("commit");

    let report = verify(&mut conn).await.expect("verify");
    assert!(
        report.is_intact(),
        "a history mixing attested and unattested entries must verify: {report:?}"
    );

    // The column really holds what was posted — otherwise the three entries above differ in
    // nothing and the mix being tested does not exist.
    let stored: Option<String> =
        sqlx::query("SELECT attestation_ref FROM ledger_entry WHERE id=$1")
            .bind(attested.id)
            .fetch_one(&mut *conn)
            .await
            .expect("read the attested entry")
            .get("attestation_ref");
    assert_eq!(
        stored.as_deref(),
        Some("attestation:01J9ZZ-meter-heartbeat")
    );
    let absent: Option<String> =
        sqlx::query("SELECT attestation_ref FROM ledger_entry WHERE id=$1")
            .bind(plain.id)
            .fetch_one(&mut *conn)
            .await
            .expect("read the unattested entry")
            .get("attestation_ref");
    assert_eq!(
        absent, None,
        "an entry posted without an attestation must store NULL, not an empty string: the two \
         hash differently"
    );

    // The database refuses a blank as well as the writer does — a seed or a psql session does not
    // pass through `NewEntry::validate`.
    let blank = sqlx::query("UPDATE ledger_entry SET attestation_ref = '  ' WHERE id = $1")
        .bind(plain.id)
        .execute(&mut *conn)
        .await;
    assert!(
        blank.is_err(),
        "the column's CHECK (or the append-only trigger) must refuse a blank attestation"
    );
}

/// Three sellers of identical shape: one whose TRANSFER the rail refused, one whose SALE was
/// unwound, and one control that nothing happened to. Returns their account keys.
///
/// Lifted out of the test below only because it grew past the hundred-line limit, and left as three
/// spelled-out arrangements rather than parameterised: they differ by one posting each, and a
/// fixture that hid that difference behind a flag would be harder to read than the repetition.
///
/// Everything is driven through `reverse_entry`, which is what the compensation worker calls. The
/// exact leg signs are its doing and they are the whole of the defect under test, so a hand-posted
/// `*_reversed` entry would prove the query and skip the thing that fills it.
async fn one_refused_one_unwound_and_a_control(pool: &PgPool) -> (String, String, String) {
    let refused = format!("seller:{}", unique_ref("refused"));
    let unwound = format!("seller:{}", unique_ref("unwound"));
    let honest = format!("seller:{}", unique_ref("honest"));
    let gateway = format!("gateway:{}", unique_ref("rev"));

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    for seller in [&refused, &unwound, &honest] {
        ensure_account(&mut tx, seller, "liability", "USD")
            .await
            .expect("account");
    }

    // Each of the three sells the same hour for the same $90.
    let settle = |seller: &str, stem: &str| {
        NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(&gateway, money(9_000)),
                Posting::credit(seller, money(9_000)).unwrap(),
            ],
        )
        .with_reference(format!("auction:{}:settle", unique_ref(stem)))
    };
    post(&mut tx, &settle(&refused, "rs"))
        .await
        .expect("settle");
    let unwound_id = post(&mut tx, &settle(&unwound, "us"))
        .await
        .expect("settle")
        .id;
    post(&mut tx, &settle(&honest, "hs")).await.expect("settle");

    // Two of them are then transferred toward their sellers — the control among them, so the
    // difference asserted below is the REVERSAL and not the transfer.
    let transfer = |seller: &str, stem: &str| {
        NewEntry::new(
            "money.transferred",
            entity(),
            vec![
                Posting::debit(seller, money(9_000)),
                Posting::credit(&gateway, money(9_000)).unwrap(),
            ],
        )
        .with_reference(format!("auction:{}:transfer", unique_ref(stem)))
    };
    let refused_id = post(&mut tx, &transfer(&refused, "rt"))
        .await
        .expect("transfer")
        .id;
    post(&mut tx, &transfer(&honest, "ht"))
        .await
        .expect("transfer");

    // …and the first one's rail says no, terminally.
    ever_one_ledger::reverse_entry(
        &mut tx,
        refused_id,
        "money.transferred",
        "auction:",
        "money.transfer_reversed",
    )
    .await
    .expect("reverse the refused transfer");
    // The second seller's SALE is unwound instead — the mirror case.
    ever_one_ledger::reverse_entry(
        &mut tx,
        unwound_id,
        "money.settled",
        "auction:",
        "money.settle_reversed",
    )
    .await
    .expect("reverse the settled sale");
    tx.commit().await.expect("commit");

    (refused, unwound, honest)
}

/// 🔴 **A refused transfer is not an earning, and a reversed sale is not still earned.**
///
/// # The defect
///
/// `credited_totals` summed every NEGATIVE posting on the account, with no predicate on the entry
/// at all. That reads a *leg* and means to read an *event*, and `reverse_entry` is defined as
/// negate every leg — so the two disagree exactly where it matters:
///
/// - `map_transfer` and `map_payout` post a POSITIVE (debit) leg on the seller, so their reversals
///   post a negative one. A terminally refused payout therefore RAISED the seller's public lifetime
///   earned figure by the refused amount: money no buyer ever paid, on the column the manifesto
///   says cannot be bought. A reversed payout does not say *the seller earned*; it says *the seller
///   never lost*.
/// - And the mirror, which the same sign test also could not see: a reversed SALE left its original
///   credit standing, because the reversal's seller leg is positive.
///
/// Both are one change — the predicate moved to `ledger_entry.kind`, and the sign test was dropped
/// rather than kept beside it, because the family nets itself and `AND amount_minor < 0` would have
/// silently preserved the second half.
///
/// The control is a third seller of identical shape with no reversal: without it, "the first reads
/// 9 000" is indistinguishable from a query that lost the transfer's leg, and "the second reads 0"
/// from a read that is simply broken.
#[tokio::test]
async fn a_reversed_transfer_is_not_an_earning_and_a_reversed_sale_is_not_still_earned() {
    let Some(pool) = pool().await else { return };
    let (refused, unwound, honest) = one_refused_one_unwound_and_a_control(&pool).await;
    let mut conn = pool.acquire().await.expect("connection");

    let totals: std::collections::HashMap<String, i64> = ever_one_ledger::credited_totals(
        &mut conn,
        &[refused.clone(), unwound.clone(), honest.clone()],
    )
    .await
    .expect("credited_totals")
    .into_iter()
    .collect();

    // The control first, so every assertion below is a difference rather than a broken read.
    assert_eq!(
        totals.get(&honest).copied(),
        Some(9_000),
        "the control: one sale, one transfer, no reversal — still $90 earned. If this is not \
         9 000 the two assertions below mean nothing: {totals:?}"
    );
    assert_eq!(
        totals.get(&refused).copied(),
        Some(9_000),
        "a transfer the rail REFUSED returns the money; it does not earn it again. This read \
         18 000 — one sale counted twice, at its exact net: {totals:?}"
    );
    assert_eq!(
        totals.get(&unwound).copied(),
        Some(0),
        "and a sale that was unwound is not still earned. This read 9 000, because the \
         reversal's seller leg is POSITIVE and a sign test cannot see it: {totals:?}"
    );

    // The balances are the second control, and they say why this was invisible: the ledger itself
    // was never wrong. Every entry balances and every posting is real — what was wrong is which of
    // them a public disclosure counts.
    assert_eq!(
        balance(&mut conn, &refused).await.unwrap(),
        -9_000,
        "the refused transfer left the money where it started, which is correct"
    );
    assert_eq!(
        balance(&mut conn, &unwound).await.unwrap(),
        0,
        "and the unwound sale left nothing owed, which is also correct"
    );
}

/// **The split IS the total — the invariant FR-041's earned clause rests on.**
///
/// Spec 019 FR-041 withholds board credit for a linked sale while requiring the money facts to stay
/// canonical. That only works if the withholding is a PARTITION of a number nothing changes: if
/// `credited_by_payer` could disagree with `credited_totals`, then "counted + excluded = earned"
/// would be a claim the product makes and cannot keep, on a public money figure.
///
/// So this asserts the identity directly, over a seller with three buyers, a reversal, and a
/// four-legged settle — because the last of those is what a naive sibling join gets wrong: a
/// `money.settled` posts the payable, the seller AND Ever's two fee legs, and joining row to row
/// would triple the credit.
/// Three buyers, a four-legged settle and one unwound sale — the fixture the identity needs.
///
/// Lifted out only because the test grew past the hundred-line limit. The four legs are the point:
/// `map_settle` posts the payable, the seller's net AND Ever's two fee accounts, so anything that
/// joins the seller's credit to its siblings row by row reads one credit as three.
async fn three_buyers_one_unwound(pool: &PgPool) -> (String, String, String) {
    let seller = format!("seller:{}", unique_ref("split"));
    let alice = format!("payable:{}", unique_ref("alice"));
    let bob = format!("payable:{}", unique_ref("bob"));
    let gateway = format!("gateway:{}", unique_ref("split"));

    let mut conn = pool.acquire().await.expect("connection");
    let mut tx = conn.begin().await.expect("begin");
    ensure_account(&mut tx, &gateway, "asset", "USD")
        .await
        .expect("account");
    ensure_account(&mut tx, &seller, "liability", "USD")
        .await
        .expect("account");
    for payer in [&alice, &bob] {
        ensure_account(&mut tx, payer, "liability", "USD")
            .await
            .expect("account");
    }

    // The real four-leg shape `map_settle` writes: the payable, the seller's net, and Ever's two
    // fee accounts. Anything that joins the seller's credit to its siblings row-by-row reads this
    // as three credits instead of one.
    let fees_buyer = "fees:ever:buyer".to_owned();
    let fees_seller = "fees:ever:seller".to_owned();
    for fee in [&fees_buyer, &fees_seller] {
        ensure_account(&mut tx, fee, "revenue", "USD")
            .await
            .expect("account");
    }
    let settle = |payer: &str, net: i64, stem: &str| {
        NewEntry::new(
            "money.settled",
            entity(),
            vec![
                Posting::debit(payer, money(net + 1_000)),
                Posting::credit(&seller, money(net)).unwrap(),
                Posting::credit(&fees_buyer, money(400)).unwrap(),
                Posting::credit(&fees_seller, money(600)).unwrap(),
            ],
        )
        .with_reference(format!("auction:{}:settle", unique_ref(stem)))
    };
    post(&mut tx, &settle(&alice, 9_000, "a1"))
        .await
        .expect("s");
    post(&mut tx, &settle(&alice, 3_000, "a2"))
        .await
        .expect("s");
    post(&mut tx, &settle(&bob, 5_000, "b1")).await.expect("s");
    // And one that is unwound, so the family nets inside its own bucket rather than beside it.
    let undone = post(&mut tx, &settle(&bob, 7_000, "b2"))
        .await
        .expect("s")
        .id;
    ever_one_ledger::reverse_entry(
        &mut tx,
        undone,
        "money.settled",
        "auction:",
        "money.settle_reversed",
    )
    .await
    .expect("unwind one of bob's sales");
    tx.commit().await.expect("commit");

    (seller, alice, bob)
}

#[tokio::test]
async fn the_per_payer_split_sums_to_the_canonical_earned_total() {
    let Some(pool) = pool().await else { return };
    let (seller, alice, bob) = three_buyers_one_unwound(&pool).await;
    let mut conn = pool.acquire().await.expect("connection");
    let split = ever_one_ledger::credited_by_payer(&mut conn, std::slice::from_ref(&seller))
        .await
        .expect("credited_by_payer");
    let total: i64 = ever_one_ledger::credited_totals(&mut conn, std::slice::from_ref(&seller))
        .await
        .expect("credited_totals")
        .first()
        .map(|(_, minor)| *minor)
        .unwrap_or_default();

    assert_eq!(
        total, 17_000,
        "the control: three sales of 9 000, 3 000 and 5 000 survive and one of 7 000 was unwound. \
         If this is not 17 000 the identity below holds vacuously: {split:?}"
    );
    assert_eq!(
        split.iter().map(|row| row.credited).sum::<i64>(),
        total,
        "🔴 the split must sum to the canonical total — FR-041 withholds a PARTITION of a figure \
         the product may not change, and a split that does not add up makes \
         `counted + excluded = earned` a promise the board cannot keep: {split:?}"
    );

    let by_buyer: std::collections::HashMap<Option<String>, i64> = split
        .iter()
        .map(|row| (row.buyer.clone(), row.credited))
        .collect();
    let alice_key = alice.strip_prefix("payable:").expect("prefix").to_owned();
    let bob_key = bob.strip_prefix("payable:").expect("prefix").to_owned();
    assert_eq!(
        by_buyer.get(&Some(alice_key)).copied(),
        Some(12_000),
        "Alice's two sales, and NOT tripled by the two fee legs beside each credit: {split:?}"
    );
    assert_eq!(
        by_buyer.get(&Some(bob_key)).copied(),
        Some(-2_000 + 7_000),
        "Bob's surviving sale, with his unwound one netted inside his own bucket rather than \
         landing in somebody else's or in the unattributed row: {split:?}"
    );
    assert!(
        !by_buyer.contains_key(&None),
        "every earned entry here names exactly one payer, so nothing is unattributed: {split:?}"
    );
}
