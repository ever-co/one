-- Two dimensions every money event must carry, and one guard postings were missing.
--
-- ── platform_entity ─────────────────────────────────────────────────────────────────────────
--
-- The merchant of record is a VARIABLE, not a constant: Ever Technologies LTD (BG) at launch,
-- Ever Co. LTD (Delaware) later, possibly others. Every money row records the entity that was
-- merchant of record AT THE TIME — a stored value, never a lookup of current config — because
-- "what did each entity earn" is two different tax filings in two different countries, and a
-- bare row cannot be disambiguated after the switch.
--
-- Backfill note: rows existing before this migration are stamped with the launch entity, which is
-- factually what they would have been. The DEFAULT is dropped immediately after: a writer that
-- forgets the entity must FAIL, not inherit whatever is current; the entity is never inferred
-- from current config.
--
-- ── rail ────────────────────────────────────────────────────────────────────────────────────
--
-- Which payment rail moved the money. A rail baked into the ACCOUNT KEY (`gateway:stripe`) would
-- make the account tree rail-shaped — a second rail would fork every balance query. The account
-- is `rail:funds` for every rail; the entry records which rail
-- moved it. NULL means the entry moved no money at a rail (an internal reclassification).
-- A guard below makes the honest option the only one: an entry that posts to `rail:funds`
-- without naming its rail is refused.
--
-- ── posting currency must match its account ─────────────────────────────────────────────────
--
-- "An account has a currency, and a posting into it must match. Mixing is a rejected write,
-- not a converted one." Enforced here, immediately (not deferred): the account row already
-- exists when the posting arrives, so there is nothing to wait for.

ALTER TABLE ledger_entry
    ADD COLUMN IF NOT EXISTS platform_entity TEXT NOT NULL DEFAULT 'ever-technologies-ltd';
ALTER TABLE ledger_entry
    ALTER COLUMN platform_entity DROP DEFAULT;

ALTER TABLE ledger_entry
    ADD COLUMN IF NOT EXISTS rail TEXT;

-- A posting's currency must be its account's currency.
CREATE OR REPLACE FUNCTION ledger_posting_currency_matches() RETURNS trigger AS $$
DECLARE
    account_currency TEXT;
BEGIN
    SELECT currency INTO account_currency FROM ledger_account WHERE id = NEW.account_id;
    IF account_currency IS NULL THEN
        RAISE EXCEPTION 'ledger posting references missing account %', NEW.account_id;
    END IF;
    IF account_currency <> NEW.currency THEN
        RAISE EXCEPTION
            'posting in % into account % which is denominated in %: mixing is a rejected write, never a converted one (D72)',
            NEW.currency, NEW.account_id, account_currency;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS ledger_posting_currency ON ledger_posting;
CREATE TRIGGER ledger_posting_currency
    BEFORE INSERT ON ledger_posting
    FOR EACH ROW EXECUTE FUNCTION ledger_posting_currency_matches();

-- An entry that moves money at the rail must say which rail. Deferred, because the entry row
-- is written before its postings, and only the postings reveal whether `rail:funds` is touched.
CREATE OR REPLACE FUNCTION ledger_entry_names_its_rail() RETURNS trigger AS $$
DECLARE
    entry_rail TEXT;
    account_key TEXT;
BEGIN
    SELECT key INTO account_key FROM ledger_account WHERE id = NEW.account_id;
    IF account_key = 'rail:funds' THEN
        SELECT rail INTO entry_rail FROM ledger_entry WHERE id = NEW.entry_id;
        IF entry_rail IS NULL THEN
            RAISE EXCEPTION
                'ledger entry % posts to rail:funds without naming its rail (doc 32)', NEW.entry_id;
        END IF;
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS ledger_posting_rail_named ON ledger_posting;
CREATE CONSTRAINT TRIGGER ledger_posting_rail_named
    AFTER INSERT ON ledger_posting
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION ledger_entry_names_its_rail();
