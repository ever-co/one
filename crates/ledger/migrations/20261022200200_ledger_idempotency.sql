-- Make the ledger's idempotency key actually enforce idempotency.
--
-- THE DEFECT THIS CLOSES
--
-- Every `MoneyCommand` carries an `idempotency_key`, `plugin-host::apply` threads it into
-- `NewEntry::reference`, and the doc comments state that retries are safe. Nothing else enforces it:
-- `ledger_entry.ulid` is UNIQUE, but `post()` mints a fresh `Ulid::new()` on every call, so the
-- constraint can never fire on a replay; `reference` has only a plain index.
--
-- Without this table, applying the same `Settle` twice posts a SECOND balanced four-leg entry: the
-- buyer's payable debited twice, the seller credited twice, both fees booked twice.
--
-- What makes it dangerous rather than obvious is that **every invariant still passes**. Each entry is
-- internally balanced, the hash chain is intact, the deferred CHECK triggers are satisfied. Balance
-- is not idempotency, and a system that only checks balance cannot see a double-booked fee.
--
-- WHY A CLAIM TABLE AND NOT `CREATE UNIQUE INDEX ON ledger_entry (kind, reference)`
--
-- That is the wrong tool. **A retroactive uniqueness constraint on an
-- append-only table is a migration that fails on history**: it succeeds only if nothing already
-- violates it, and a ledger's whole purpose is to keep everything that ever happened. It fails
-- at once on a database that holds two entries of one kind and reference, and in
-- production it would fail at the worst possible moment, against rows that cannot simply be
-- deleted, because correcting a ledger means posting a reversal, not removing a line.
--
-- A separate claim table has none of those problems. It needs no backfill, it cannot fail on legacy
-- rows, and it enforces the rule **going forward** — which is all that was ever wanted, since
-- historical duplicates are a reconciliation question, not something a schema change should decide.
CREATE TABLE IF NOT EXISTS ledger_idempotency (
    -- The pair that identifies one money action. `kind` is part of the key because references are
    -- not uniformly idempotency keys: `map_capture` sets the reference to the hold id, so
    -- `money.held` and `money.captured` legitimately share one — two facts about the same object.
    kind        TEXT   NOT NULL,
    reference   TEXT   NOT NULL,

    -- The entry this key produced. A replay returns it instead of writing a new one.
    -- ON DELETE RESTRICT rather than CASCADE: ledger entries are never deleted (triggers refuse it),
    -- so a cascade here would be dead code that quietly describes an impossible policy.
    entry_id    BIGINT NOT NULL REFERENCES ledger_entry (id) ON DELETE RESTRICT,

    claimed_at  TIMESTAMPTZ NOT NULL DEFAULT now(),

    PRIMARY KEY (kind, reference)
);

COMMENT ON TABLE ledger_idempotency IS
    'Claims (kind, reference) for one ledger entry so a replayed money command returns the original '
    'instead of posting a second balanced entry. Separate from ledger_entry because a retroactive '
    'unique constraint on an append-only table cannot be applied over existing history.';
