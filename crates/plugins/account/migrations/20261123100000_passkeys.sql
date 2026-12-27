-- Passkeys (spec 044 decision 26a). A `passkey` factor keeps its WebAuthn credential
-- id and COSE public key (neither is secret), its signature counter, and, while pending, the
-- challenge its registration must answer.
ALTER TABLE p_account.factors DROP CONSTRAINT IF EXISTS factors_kind_check;
ALTER TABLE p_account.factors
    ADD CONSTRAINT factors_kind_check CHECK (kind IN ('totp', 'passkey'));
ALTER TABLE p_account.factors
    ADD COLUMN IF NOT EXISTS credential_id TEXT,
    ADD COLUMN IF NOT EXISTS public_key    TEXT,
    ADD COLUMN IF NOT EXISTS sign_count    BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS challenge     TEXT;
-- One account registers a passkey once (another account naming the same id blocks nobody).
CREATE UNIQUE INDEX IF NOT EXISTS factors_credential
    ON p_account.factors (account_id, credential_id) WHERE credential_id IS NOT NULL;

-- The challenge a session's passkey step-up must answer: one at a time, used once.
CREATE TABLE IF NOT EXISTS p_account.challenges (
    session_id TEXT        PRIMARY KEY,
    account_id TEXT        NOT NULL,
    challenge  TEXT        NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
