-- One private node enrollment for the lifetime of this store. The claim,
-- session, recovery hashes and audit are committed in the same transaction.
CREATE TABLE gtw_enrollment (
    one INTEGER PRIMARY KEY NOT NULL CHECK (one = 1),
    binding TEXT NOT NULL,
    offer BLOB,
    expires INTEGER,
    person TEXT UNIQUE,
    consumed INTEGER,
    CHECK ((offer IS NULL) = (expires IS NULL)),
    CHECK ((person IS NULL) = (consumed IS NULL)),
    CHECK (person IS NULL OR offer IS NULL),
    CHECK (length(offer) = 32)
) STRICT;

CREATE TABLE gtw_recovery (
    hash BLOB PRIMARY KEY NOT NULL CHECK (length(hash) = 32),
    person TEXT NOT NULL REFERENCES gtw_enrollment(person)
) STRICT;
