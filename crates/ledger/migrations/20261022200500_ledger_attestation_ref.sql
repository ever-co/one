-- The attestation reference on settlement ledger entries.
--
-- This field is a commitment rather than a deferral, because it cannot wait: the ledger is
-- append-only, and adding fields later is the expensive migration.
-- Autonomous agent sellers stay switched off, but the column an autonomous settlement points at
-- is cheap on a short ledger and expensive once the books are long, so it exists from the start,
-- empty.
--
-- What it holds: a typed OPAQUE REFERENCE to a registry or evidence record —
-- an attestation's id, not the attestation itself. TEXT for the same reason `reference` beside it
-- is TEXT: the ledger must not take a foreign key on a table some plugin owns.
--
-- NULLABLE, no default, no backfill, and that is load-bearing rather than lazy. Every entry
-- already on the books was written by an algorithm that did not hash this field; a DEFAULT would
-- change what those rows say, and a backfill would invent an attestation nobody made. The hash
-- function skips the field entirely when it is NULL, so every existing row's hash still verifies
-- byte-for-byte and `verify` needs no re-baseline. See `hash_entry` in crates/ledger/src/lib.rs.
ALTER TABLE ledger_entry
    ADD COLUMN IF NOT EXISTS attestation_ref TEXT;

-- The empty string is not a weaker attestation than none — it is a different one, and it would
-- hash differently from NULL while meaning the same thing to a reader. The writer refuses it in
-- `NewEntry::validate`; this is the same refusal one layer down, where a seed or a psql session
-- cannot talk its way past it.
ALTER TABLE ledger_entry
    ADD CONSTRAINT ledger_entry_attestation_ref_not_blank
    CHECK (attestation_ref IS NULL OR length(btrim(attestation_ref)) > 0);
