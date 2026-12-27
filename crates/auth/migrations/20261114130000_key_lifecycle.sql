-- Spec 044 / H23: service accounts and the key lifecycle. Expand-only: existing accounts are
-- people and existing keys personal; every new column is nullable or has a default.
ALTER TABLE one_accounts
    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'person' CHECK (kind IN ('person', 'service'));

ALTER TABLE one_api_keys
    -- `personal` (`one_…`), `deploy` (`oned_…`, a service account's), `federated` (minted by a trust rule).
    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'personal'
        CHECK (kind IN ('personal', 'deploy', 'federated')),
    -- The scopes the key may act in (projects, environments, resources), narrowing its owner's.
    ADD COLUMN IF NOT EXISTS restrict JSONB,
    -- A paused key answers 401 `key_paused` until resumed.
    ADD COLUMN IF NOT EXISTS paused_at TIMESTAMPTZ,
    -- After a roll, the previous secret's hash, valid until `overlap_until`.
    ADD COLUMN IF NOT EXISTS rolled_hash TEXT,
    ADD COLUMN IF NOT EXISTS overlap_until TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS allowed_cidrs CIDR[],
    ADD COLUMN IF NOT EXISTS rate_limit_per_minute INT,
    ADD COLUMN IF NOT EXISTS expiry_warned_at TIMESTAMPTZ;
