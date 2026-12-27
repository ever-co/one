-- The money ledger: append-only, double-entry, hash-chained.
--
-- Every property here is enforced by the database rather than by the code that writes to it,
-- because the code that writes to it will be written many times and by many hands, and a money
-- ledger that depends on everyone remembering the rules is a ledger with no rules.
--
--   Append-only    — UPDATE and DELETE are revoked by rule. A correction is a compensating entry.
--   Double-entry   — the postings of one entry must sum to zero. Enforced by a trigger, because a
--                    CHECK constraint cannot see across rows.
--   Hash-chained   — each entry commits to its predecessor, so a silently altered history does not
--                    verify. Detection, not prevention: the append-only rules do the preventing.

CREATE TABLE IF NOT EXISTS ledger_account (
    id          BIGSERIAL PRIMARY KEY,
    -- Stable, human-meaningful key: 'seller:01J9…', 'fees:ever', 'gateway:stripe'.
    key         TEXT        NOT NULL UNIQUE,
    -- What the sign of a balance MEANS for this account, in accounting terms. Getting this wrong
    -- is how a ledger balances perfectly while describing the opposite of reality.
    kind        TEXT        NOT NULL CHECK (kind IN ('asset', 'liability', 'revenue', 'expense')),
    currency    TEXT        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS ledger_entry (
    id          BIGSERIAL   PRIMARY KEY,
    -- ULID, assigned by the writer; also the idempotency key for the action that caused it.
    ulid        TEXT        NOT NULL UNIQUE,
    -- What happened, e.g. 'bid.captured', 'slot.settled', 'refund.issued'.
    kind        TEXT        NOT NULL,
    -- Free-form reference to the domain object that caused this. Deliberately NOT a foreign key:
    -- plugins own their own tables, and the ledger must not depend on any of them.
    reference   TEXT,
    occurred_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The chain. `prev_hash` of the first entry is the empty string.
    prev_hash   TEXT        NOT NULL,
    hash        TEXT        NOT NULL
);

CREATE TABLE IF NOT EXISTS ledger_posting (
    id          BIGSERIAL PRIMARY KEY,
    entry_id    BIGINT    NOT NULL REFERENCES ledger_entry(id),
    account_id  BIGINT    NOT NULL REFERENCES ledger_account(id),
    -- Signed minor units. Debit positive, credit negative; the two must cancel within an entry.
    amount_minor BIGINT   NOT NULL,
    currency    TEXT      NOT NULL
);

CREATE INDEX IF NOT EXISTS ledger_posting_account ON ledger_posting (account_id);
CREATE INDEX IF NOT EXISTS ledger_posting_entry   ON ledger_posting (entry_id);
CREATE INDEX IF NOT EXISTS ledger_entry_reference ON ledger_entry (reference);

-- ── Append-only, enforced ───────────────────────────────────────────────────────────────────
--
-- A rule that raises rather than a permission grant: permissions vary by deployment and by who
-- connects, and a self-hoster running as the owning role would silently lose the guarantee.
CREATE OR REPLACE FUNCTION ledger_immutable() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION
        'ledger is append-only: % on % is not permitted. Post a compensating entry instead.',
        TG_OP, TG_TABLE_NAME;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS ledger_entry_immutable ON ledger_entry;
CREATE TRIGGER ledger_entry_immutable
    BEFORE UPDATE OR DELETE ON ledger_entry
    FOR EACH ROW EXECUTE FUNCTION ledger_immutable();

DROP TRIGGER IF EXISTS ledger_posting_immutable ON ledger_posting;
CREATE TRIGGER ledger_posting_immutable
    BEFORE UPDATE OR DELETE ON ledger_posting
    FOR EACH ROW EXECUTE FUNCTION ledger_immutable();

-- ── Double-entry, enforced ──────────────────────────────────────────────────────────────────
--
-- Checked at COMMIT rather than per row, because an entry's postings are inserted one at a time
-- and are legitimately unbalanced in between. A constraint trigger deferred to the end of the
-- transaction is the only way to state "this must hold once you are finished".
CREATE OR REPLACE FUNCTION ledger_entry_balances() RETURNS trigger AS $$
DECLARE
    imbalance BIGINT;
BEGIN
    SELECT COALESCE(SUM(amount_minor), 0) INTO imbalance
    FROM ledger_posting WHERE entry_id = NEW.entry_id;

    IF imbalance <> 0 THEN
        RAISE EXCEPTION
            'ledger entry % does not balance: postings sum to % minor units, expected 0',
            NEW.entry_id, imbalance;
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS ledger_posting_balances ON ledger_posting;
CREATE CONSTRAINT TRIGGER ledger_posting_balances
    AFTER INSERT ON ledger_posting
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION ledger_entry_balances();

-- A single-currency rule per entry: mixing currencies inside one entry would let it "balance"
-- across units that are not comparable, which is the most expensive way to be exactly wrong.
CREATE OR REPLACE FUNCTION ledger_entry_single_currency() RETURNS trigger AS $$
DECLARE
    currencies INT;
BEGIN
    SELECT COUNT(DISTINCT currency) INTO currencies
    FROM ledger_posting WHERE entry_id = NEW.entry_id;

    IF currencies > 1 THEN
        RAISE EXCEPTION 'ledger entry % mixes % currencies in one entry', NEW.entry_id, currencies;
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS ledger_posting_single_currency ON ledger_posting;
CREATE CONSTRAINT TRIGGER ledger_posting_single_currency
    AFTER INSERT ON ledger_posting
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION ledger_entry_single_currency();
